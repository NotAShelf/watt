use std::{
  cmp::Reverse,
  collections::HashMap,
  fmt,
  time::Duration,
};

use misstep::{
  bail,
  ensure,
  report,
};
use serde::Serialize;
use watt_platform::{
  cpu::frequency::Frequency,
  vm::{
    validate_hugepage_defrag,
    validate_hugepage_mode,
  },
};

use super::{
  CpusDelta,
  DaemonConfig,
  Expression,
  Rule,
  telemetry::parse_window,
};

mod constants;
mod expressions;
mod hardware;

pub use expressions::visit_rule_duration_windows;

/// Parses a duration from a string expression that needs no telemetry.
#[must_use]
pub fn constant_duration(expression: &Expression) -> Option<Duration> {
  let constants::Constant::String(value) =
    constants::analyze(expression).ok()?
  else {
    return None;
  };
  parse_window(value).ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
  Error,
  Warning,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Diagnostic {
  pub severity: Severity,
  pub rule:     String,
  pub priority: u16,
  pub field:    String,
  pub message:  String,
}

impl Diagnostic {
  fn new(
    severity: Severity,
    rule: &Rule,
    field: impl Into<String>,
    message: impl Into<String>,
  ) -> Self {
    Self {
      severity,
      rule: rule.name.clone(),
      priority: rule.priority,
      field: field.into(),
      message: message.into(),
    }
  }

  fn error(
    rule: &Rule,
    field: impl Into<String>,
    message: impl Into<String>,
  ) -> Self {
    Self::new(Severity::Error, rule, field, message)
  }

  fn warning(
    rule: &Rule,
    field: impl Into<String>,
    message: impl Into<String>,
  ) -> Self {
    Self::new(Severity::Warning, rule, field, message)
  }
}

impl fmt::Display for Diagnostic {
  fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(
      output,
      "rule {:?} (priority {}), {}: {}",
      self.rule, self.priority, self.field, self.message
    )
  }
}

/// Logs warning diagnostics.
///
/// # Errors
///
/// Returns a single error containing all diagnostics with error severity.
pub fn report(diagnostics: Vec<Diagnostic>) -> misstep::Result<()> {
  let (errors, warnings): (Vec<_>, Vec<_>) = diagnostics
    .into_iter()
    .partition(|diagnostic| diagnostic.severity == Severity::Error);

  for warning in warnings {
    log::warn!("{warning}");
  }

  ensure!(
    errors.is_empty(),
    "{}",
    errors
      .iter()
      .map(ToString::to_string)
      .collect::<Vec<_>>()
      .join("\n")
  );
  Ok(())
}

impl DaemonConfig {
  /// Checks rule identities, expression types, and constant action bounds.
  pub fn verify_static(&self) -> Vec<Diagnostic> {
    let mut diagnostics = self.verify_rule_identities();
    for rule in &self.rules {
      expressions::verify_rule_expressions(rule, &mut diagnostics);
      verify_condition(rule, &mut diagnostics);
      verify_selections(rule, &mut diagnostics);
      expressions::verify_action_types(rule, &mut diagnostics);
      if rule.cpu.online.is_some() && rule.cpu.for_.is_none() {
        diagnostics.push(Diagnostic::error(
          rule,
          "cpu.online",
          "requires an explicit cpu.for selector",
        ));
      }
      verify_vm_numbers(rule, &mut diagnostics);
      verify_vm_conflicts(rule, &mut diagnostics);
      verify_vm_modes(rule, &mut diagnostics);
      verify_device_numbers(rule, &mut diagnostics);
      verify_charge_threshold_values(rule, &mut diagnostics);
      if let Some(error) =
        literal_epp_error(rule.cpu.energy_performance_preference.as_ref())
      {
        diagnostics.push(Diagnostic::error(
          rule,
          "cpu.energy-performance-preference",
          error,
        ));
      }
      verify_bounds(
        rule,
        [
          ("cpu.frequency-mhz-minimum", &rule.cpu.frequency_mhz_minimum),
          ("cpu.frequency-mhz-maximum", &rule.cpu.frequency_mhz_maximum),
        ],
        constant_frequency,
        &mut diagnostics,
      );
      verify_bounds(
        rule,
        [
          (
            "cpu.pstate-min-performance-percent",
            &rule.cpu.pstate_min_performance_percent,
          ),
          (
            "cpu.pstate-max-performance-percent",
            &rule.cpu.pstate_max_performance_percent,
          ),
        ],
        constant_percentage,
        &mut diagnostics,
      );
      verify_bounds(
        rule,
        [
          (
            "uncore.frequency-khz-minimum",
            &rule.uncore.frequency_khz_minimum,
          ),
          (
            "uncore.frequency-khz-maximum",
            &rule.uncore.frequency_khz_maximum,
          ),
        ],
        constant_unsigned_integer,
        &mut diagnostics,
      );
    }
    verify_shadowed_conditions(&self.rules, &mut diagnostics);
    diagnostics
  }

  #[must_use]
  pub fn verify_rule_identities(&self) -> Vec<Diagnostic> {
    let mut names = HashMap::new();
    let mut priorities = HashMap::new();
    let mut diagnostics = Vec::new();
    for rule in &self.rules {
      if let Some(priority) = names.insert(&rule.name, rule.priority) {
        diagnostics.push(Diagnostic::error(
          rule,
          "name",
          format!("name is also used at priority {priority}"),
        ));
      }
      if let Some(name) = priorities.insert(rule.priority, &rule.name) {
        diagnostics.push(Diagnostic::error(
          rule,
          "priority",
          format!("priority is also used by rule {name:?}"),
        ));
      }
    }
    diagnostics
  }
}

fn verify_vm_modes(rule: &Rule, diagnostics: &mut Vec<Diagnostic>) {
  for (field, expression, validate) in [
    (
      "vm.transparent-hugepages",
      &rule.vm.transparent_hugepages,
      validate_hugepage_mode as fn(&str) -> misstep::Result<()>,
    ),
    (
      "vm.transparent-hugepage-defrag",
      &rule.vm.transparent_hugepage_defrag,
      validate_hugepage_defrag,
    ),
  ] {
    if let Some(expression) = expression
      && let Ok(constants::Constant::String(value)) =
        constants::analyze(expression)
      && let Err(error) = validate(value)
    {
      diagnostics.push(Diagnostic::error(rule, field, error.to_string()));
    }
  }
}

fn verify_device_numbers(rule: &Rule, diagnostics: &mut Vec<Diagnostic>) {
  type Limit = (u64, fn(u64) -> bool);

  let resume_latency =
    rule
      .cpu
      .pm_qos_resume_latency_us
      .as_ref()
      .filter(|expression| {
        !matches!(
          constants::analyze(expression),
          Ok(constants::Constant::String("n/a"))
        )
      });
  let fields: [(&str, Option<&Expression>, Option<Limit>); 8] = [
    (
      "cpu.dma-latency-us",
      rule.cpu.dma_latency_us.as_ref(),
      Some((i32::MAX as u64, |value| i32::try_from(value).is_ok())),
    ),
    ("cpu.pm-qos-resume-latency-us", resume_latency, None),
    ("disk.readahead-kib", rule.disk.readahead_kib.as_ref(), None),
    (
      "disk.apm",
      rule.disk.apm.as_ref(),
      Some((u64::from(u8::MAX), |value| u8::try_from(value).is_ok())),
    ),
    (
      "disk.spindown",
      rule.disk.spindown.as_ref(),
      Some((u64::from(u8::MAX), |value| u8::try_from(value).is_ok())),
    ),
    (
      "audio.timeout-seconds",
      rule.audio.timeout_seconds.as_ref(),
      None,
    ),
    (
      "usb.autosuspend-delay-seconds",
      rule.usb.autosuspend_delay_seconds.as_ref(),
      Some((u64::MAX / super::MILLIS_PER_SECOND, |value| {
        super::usb_autosuspend_delay_ms(value).is_some()
      })),
    ),
    (
      "gpu.panel-power-savings",
      rule.gpu.panel_power_savings.as_ref(),
      Some((u64::from(super::MAX_PANEL_POWER_SAVINGS), |value| {
        super::panel_power_savings(value).is_some()
      })),
    ),
  ];
  for (field, expression, limit) in fields {
    let result = constant_unsigned_integer(expression).and_then(|value| {
      if let Some((value, (maximum, check))) = value.zip(limit) {
        ensure!(check(value), "value {value} exceeds maximum {maximum}");
      }
      Ok(())
    });
    if let Err(error) = result {
      diagnostics.push(Diagnostic::error(rule, field, error.to_string()));
    }
  }
}

fn verify_vm_conflicts(rule: &Rule, diagnostics: &mut Vec<Diagnostic>) {
  for (bytes_field, bytes, ratio_field, ratio) in [
    (
      "vm.dirty-bytes",
      &rule.vm.dirty_bytes,
      "vm.dirty-ratio",
      &rule.vm.dirty_ratio,
    ),
    (
      "vm.dirty-background-bytes",
      &rule.vm.dirty_background_bytes,
      "vm.dirty-background-ratio",
      &rule.vm.dirty_background_ratio,
    ),
  ] {
    if let (Ok(Some(_)), Ok(Some(_))) = (
      constant_unsigned_integer(bytes.as_ref()),
      constant_percentage(ratio.as_ref()),
    ) {
      diagnostics.push(Diagnostic::error(
        rule,
        bytes_field,
        format!("conflicts with `{ratio_field}`"),
      ));
    }
  }
}

fn verify_vm_numbers(rule: &Rule, diagnostics: &mut Vec<Diagnostic>) {
  for (field, error) in [
    (
      "vm.dirty-bytes",
      constant_unsigned_integer(rule.vm.dirty_bytes.as_ref()).err(),
    ),
    (
      "vm.dirty-background-bytes",
      constant_unsigned_integer(rule.vm.dirty_background_bytes.as_ref()).err(),
    ),
    (
      "vm.dirty-ratio",
      constant_percentage(rule.vm.dirty_ratio.as_ref()).err(),
    ),
    (
      "vm.dirty-background-ratio",
      constant_percentage(rule.vm.dirty_background_ratio.as_ref()).err(),
    ),
  ] {
    if let Some(error) = error {
      diagnostics.push(Diagnostic::error(rule, field, error.to_string()));
    }
  }
}

fn expression_type(expression: &Expression) -> Option<&'static str> {
  expression_type_bounded(expression, 0)
}

fn expression_type_bounded(
  expression: &Expression,
  depth: usize,
) -> Option<&'static str> {
  use Expression::{
    All,
    And,
    Any,
    BatteryCycles,
    BatteryCyclesFor,
    BatteryHealth,
    BatteryHealthFor,
    Boolean,
    CpuCoreCount,
    CpuFrequencyMaximum,
    CpuFrequencyMinimum,
    CpuIdleSeconds,
    CpuScalingMaximum,
    CpuTemperature,
    CpuTemperatureVolatility,
    CpuUsage,
    CpuUsageSince,
    CpuUsageVolatility,
    Discharging,
    Divide,
    Equal,
    FirstAvailableEnergyPerfBias,
    FirstAvailableEnergyPerformancePreference,
    FirstAvailableGovernor,
    FirstAvailablePlatformProfile,
    FrequencyAvailable,
    HourOfDay,
    IfElse,
    IsBatteryAvailable,
    IsChassisType,
    IsDriverLoaded,
    IsEnergyPerfBiasAvailable,
    IsEnergyPerformancePreferenceAvailable,
    IsGovernorAvailable,
    IsPlatformProfileAvailable,
    IsUnset,
    LessThan,
    LidClosed,
    List,
    LoadAverageSince,
    Maximum,
    Minimum,
    Minus,
    MoreThan,
    Multiply,
    Not,
    Number,
    Or,
    Plus,
    Power,
    PowerProfilePreference,
    PowerSupplyCharge,
    PowerSupplyDischargeRate,
    String,
    TurboAvailable,
    VirtualMachine,
  };

  if depth >= 64 {
    return None;
  }
  if let Ok(value) = constants::analyze(expression)
    && let Some(kind) = value.kind()
  {
    return Some(kind);
  }
  match expression {
    Boolean(_)
    | IsGovernorAvailable { .. }
    | IsEnergyPerformancePreferenceAvailable { .. }
    | IsEnergyPerfBiasAvailable { .. }
    | IsPlatformProfileAvailable { .. }
    | IsChassisType { .. }
    | IsDriverLoaded { .. }
    | IsBatteryAvailable { .. }
    | FrequencyAvailable
    | TurboAvailable
    | LidClosed
    | VirtualMachine
    | Discharging
    | LessThan { .. }
    | MoreThan { .. }
    | Equal { .. }
    | IsUnset { .. }
    | And { .. }
    | Or { .. }
    | All { .. }
    | Any { .. }
    | Not { .. } => Some("boolean"),
    Number(_)
    | CpuUsage
    | CpuUsageVolatility
    | CpuUsageSince { .. }
    | LoadAverageSince { .. }
    | CpuTemperature
    | CpuTemperatureVolatility
    | CpuIdleSeconds
    | CpuFrequencyMaximum
    | CpuFrequencyMinimum
    | CpuScalingMaximum
    | CpuCoreCount
    | HourOfDay
    | PowerSupplyCharge
    | PowerSupplyDischargeRate
    | BatteryCycles
    | BatteryHealth
    | BatteryCyclesFor { .. }
    | BatteryHealthFor { .. }
    | Plus { .. }
    | Minus { .. }
    | Multiply { .. }
    | Power { .. }
    | Divide { .. }
    | Minimum { .. }
    | Maximum { .. } => Some("number"),
    String(_)
    | FirstAvailableGovernor { .. }
    | FirstAvailableEnergyPerformancePreference { .. }
    | FirstAvailableEnergyPerfBias { .. }
    | FirstAvailablePlatformProfile { .. }
    | PowerProfilePreference => Some("string"),
    List(_) => Some("list"),
    IfElse {
      condition,
      consequence,
      alternative,
    } => {
      let depth = depth + 1;
      let consequence = expression_type_bounded(consequence, depth);
      let alternative = alternative
        .as_deref()
        .map(|value| expression_type_bounded(value, depth));
      match constants::boolean(condition) {
        Some(true) => consequence,
        Some(false) => alternative.flatten(),
        None => {
          consequence
            .filter(|kind| alternative.is_none_or(|other| other == Some(*kind)))
        },
      }
    },
  }
}

fn verify_selections(rule: &Rule, diagnostics: &mut Vec<Diagnostic>) {
  for (field, expression, subject, expected) in [
    ("cpu.for", &rule.cpu.for_, "CPU", "number"),
    ("uncore.for", &rule.uncore.for_, "device", "string"),
    ("disk.for", &rule.disk.for_, "device", "string"),
    ("usb.for", &rule.usb.for_, "device", "string"),
    ("gpu.for", &rule.gpu.for_, "device", "string"),
    ("power.for", &rule.power.for_, "device", "string"),
  ] {
    let Some(expression) = expression else {
      continue;
    };
    let items: Vec<_> = match (constants::analyze(expression), expression) {
      (Ok(constants::Constant::List(values)), _) => {
        values
          .iter()
          .map(|value| {
            let number = match value {
              constants::Constant::Number(number) => Some(*number),
              _ => None,
            };
            (value.kind(), number)
          })
          .collect()
      },
      (_, Expression::List(values)) => {
        values
          .iter()
          .map(|value| (expression_type(value), folded_number(value)))
          .collect()
      },
      _ => {
        if expression_type(expression).is_some_and(|kind| kind != "list") {
          diagnostics.push(Diagnostic::error(
            rule,
            field,
            format!("{subject} selection must be a list"),
          ));
        }
        continue;
      },
    };
    for (index, (kind, number)) in items.into_iter().enumerate() {
      let result = if kind.is_some_and(|kind| kind != expected) {
        Err(report!("{subject} selection item must be a {expected}"))
      } else if field == "cpu.for"
        && let Some(number) = number
      {
        CpusDelta::cpu_number(Expression::Number(number)).map(|_| ())
      } else {
        Ok(())
      };
      if let Err(error) = result {
        diagnostics.push(Diagnostic::error(
          rule,
          format!("{field}[{index}]"),
          error.to_string(),
        ));
      }
    }
  }
}

fn verify_condition(rule: &Rule, diagnostics: &mut Vec<Diagnostic>) {
  let diagnostic = match constants::boolean(&rule.condition) {
    Some(false) => {
      Diagnostic::warning(
        rule,
        "if",
        "rule never matches because its condition is false",
      )
    },
    Some(true) if rule.condition != Expression::Boolean(true) => {
      Diagnostic::warning(rule, "if", "rule condition always evaluates to true")
    },
    _ if expression_type(&rule.condition)
      .is_some_and(|kind| kind != "boolean") =>
    {
      Diagnostic::error(rule, "if", "condition must be a boolean")
    },
    _ => return,
  };
  diagnostics.push(diagnostic);
}

fn verify_charge_threshold_values(
  rule: &Rule,
  diagnostics: &mut Vec<Diagnostic>,
) {
  for (field, expression) in [
    (
      "power.charge-threshold-start",
      &rule.power.charge_threshold_start,
    ),
    (
      "power.charge-threshold-end",
      &rule.power.charge_threshold_end,
    ),
  ] {
    if let Err(error) = constant_percentage(expression.as_ref()) {
      diagnostics.push(Diagnostic::error(rule, field, error.to_string()));
    }
  }
}

fn literal_epp_error(expression: Option<&Expression>) -> Option<String> {
  let expression = expression?;
  if expression_type(expression)
    .is_some_and(|kind| kind != "string" && kind != "number")
  {
    return Some("EPP must be a string or an integer from 0 to 255".into());
  }
  let invalid = match constants::analyze(expression).ok()? {
    constants::Constant::String(value) => {
      value.parse::<f64>().is_ok() && value.parse::<u8>().is_err()
    },
    constants::Constant::Number(value) => super::numeric_epp(value).is_none(),
    _ => false,
  };
  invalid.then(|| super::NUMERIC_EPP_ERROR.into())
}

fn verify_bounds<T: Copy + PartialOrd + fmt::Display>(
  rule: &Rule,
  fields: [(&str, &Option<Expression>); 2],
  convert: fn(Option<&Expression>) -> misstep::Result<Option<T>>,
  diagnostics: &mut Vec<Diagnostic>,
) {
  let mut bounds = [None, None];
  for (bound, (field, expression)) in bounds.iter_mut().zip(fields) {
    match convert(expression.as_ref()) {
      Ok(value) => *bound = value,
      Err(error) => {
        diagnostics.push(Diagnostic::error(rule, field, error.to_string()));
      },
    }
  }
  if let [Some(minimum), Some(maximum)] = bounds
    && minimum > maximum
  {
    diagnostics.push(Diagnostic::error(
      rule,
      fields[0].0,
      format!("minimum {minimum} exceeds maximum {maximum}"),
    ));
  }
}

fn constant_number<T>(
  expression: Option<&Expression>,
  type_error: &str,
  convert: fn(f64) -> misstep::Result<T>,
) -> misstep::Result<Option<T>> {
  let Some(expression) = expression else {
    return Ok(None);
  };
  if expression_type(expression).is_some_and(|kind| kind != "number") {
    bail!("{type_error}");
  }
  folded_number(expression).map(convert).transpose()
}

fn constant_frequency(
  expression: Option<&Expression>,
) -> misstep::Result<Option<Frequency>> {
  constant_number(
    expression,
    "frequency must be a number in MHz",
    Frequency::from_mhz,
  )
}

fn constant_percentage(
  expression: Option<&Expression>,
) -> misstep::Result<Option<u8>> {
  constant_number(expression, "percentage must be a number", super::percentage)
}

fn constant_unsigned_integer(
  expression: Option<&Expression>,
) -> misstep::Result<Option<u64>> {
  constant_number(
    expression,
    "value must be an unsigned integer",
    super::unsigned_integer,
  )
}

// Operator errors are reported by expression verification, so they are
// discarded here.
fn folded_number(expression: &Expression) -> Option<f64> {
  constants::number(expression).ok().flatten()
}

fn verify_shadowed_conditions(
  rules: &[Rule],
  diagnostics: &mut Vec<Diagnostic>,
) {
  let mut sorted: Vec<_> = rules.iter().collect();
  sorted.sort_by_key(|rule| Reverse(rule.priority));
  let mut seen: Vec<&Rule> = Vec::new();
  for rule in sorted {
    if constants::boolean(&rule.condition) == Some(false) {
      continue;
    }
    if let Some(previous) = seen.iter().find(|previous| shadows(previous, rule))
    {
      diagnostics.push(Diagnostic::warning(
        rule,
        "if",
        format!(
          "configured actions are shadowed by higher-priority rule {:?} \
           whenever this condition matches",
          previous.name
        ),
      ));
    }
    if shadow_candidate(rule, diagnostics) {
      seen.push(rule);
    }
  }
}

fn shadows(higher: &Rule, lower: &Rule) -> bool {
  higher.priority > lower.priority
    && (higher.condition == lower.condition
      || constants::boolean(&higher.condition) == Some(true))
    && actions_cover(higher, lower)
}

fn shadow_candidate(rule: &Rule, diagnostics: &[Diagnostic]) -> bool {
  !diagnostics.iter().any(|diagnostic| {
    diagnostic.rule == rule.name && diagnostic.severity == Severity::Error
  }) && expressions::rule_expressions(rule)
    .filter(|(field, _)| *field != "if")
    .all(|(_, expression)| {
      constants::analyze(expression).is_ok_and(|value| value.kind().is_some())
    })
}

// Dynamic selectors can select different devices, so selectors must be
// identical.
#[expect(
  clippy::case_sensitive_file_extension_comparisons,
  reason = "The suffix identifies a case-sensitive config field, not a file"
)]
fn actions_cover(higher: &Rule, lower: &Rule) -> bool {
  let higher_fields: HashMap<_, _> =
    expressions::rule_expressions(higher).collect();
  let mut has_action = false;
  for (field, expression) in expressions::rule_expressions(lower) {
    if field == "if" {
      continue;
    }
    if field.ends_with(".for") {
      if higher_fields.get(field).copied() != Some(expression) {
        return false;
      }
    } else {
      has_action = true;
      if !higher_fields.contains_key(field) {
        return false;
      }
    }
  }
  has_action && same_selectors(higher, lower)
}

fn same_selectors(a: &Rule, b: &Rule) -> bool {
  selectors(a) == selectors(b)
}

const fn selectors(rule: &Rule) -> [&Option<Expression>; 6] {
  [
    &rule.cpu.for_,
    &rule.disk.for_,
    &rule.usb.for_,
    &rule.gpu.for_,
    &rule.uncore.for_,
    &rule.power.for_,
  ]
}

#[cfg(test)] mod tests;
