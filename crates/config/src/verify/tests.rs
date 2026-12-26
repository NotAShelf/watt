use std::{
  fs,
  time::Duration,
};

use super::*;

pub(super) fn rule_config(fields: &str) -> DaemonConfig {
  toml::from_str(&format!("[[rule]]\nname='test'\npriority=1\n{fields}\n"))
    .unwrap()
}

pub(super) fn load_rule(fields: &str) -> misstep::Result<DaemonConfig> {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("config.toml");
  fs::write(
    &path,
    format!("[[rule]]\nname='test'\npriority=1\n{fields}\n"),
  )
  .unwrap();
  DaemonConfig::load_from(Some(&path))
}

pub(super) fn load_error(fields: &str) -> String {
  load_rule(fields).unwrap_err().to_string()
}

fn fields(diagnostics: &[Diagnostic]) -> Vec<&str> {
  diagnostics
    .iter()
    .map(|diagnostic| diagnostic.field.as_str())
    .collect()
}

fn has_error(diagnostics: &[Diagnostic], field: &str) -> bool {
  diagnostics.iter().any(|diagnostic| {
    diagnostic.field == field && diagnostic.severity == Severity::Error
  })
}

#[test]
fn reports_invalid_cpu_selector_items_and_scalars() {
  let config: DaemonConfig = toml::from_str(
    r#"
[[rule]]
name = "invalid"
priority = 1
cpu.for = [0, -1, 0.5, 4294967296, "zero"]
[[rule]]
name = "scalar"
priority = 2
cpu.for = 0
[[rule]]
name = "dynamic"
priority = 3
cpu.for = [0, 0, "%cpu-core-count"]
"#,
  )
  .unwrap();
  let diagnostics = config.verify_static();
  assert_eq!(fields(&diagnostics), [
    "cpu.for[1]",
    "cpu.for[2]",
    "cpu.for[3]",
    "cpu.for[4]",
    "cpu.for"
  ]);
  assert_eq!(diagnostics[4].rule, "scalar");
}

#[test]
fn device_selector_diagnostics_identify_invalid_literal_items() {
  for device in ["uncore", "disk", "usb", "gpu", "power"] {
    let diagnostics = rule_config(&format!(
      "{device}.for=['device0', 0, true, [], '$power-profile-preference']"
    ))
    .verify_static();
    assert_eq!(fields(&diagnostics), [
      format!("{device}.for[1]"),
      format!("{device}.for[2]"),
      format!("{device}.for[3]")
    ]);
    for selection in ["'device0'", "0", "true"] {
      let diagnostics =
        rule_config(&format!("{device}.for={selection}")).verify_static();
      assert_eq!(diagnostics.len(), 1);
      assert_eq!(diagnostics[0].field, format!("{device}.for"));
      assert!(diagnostics[0].message.contains("must be a list"));
    }
    assert_eq!(
      rule_config(&format!(
        "{device}.for=['device0', '$power-profile-preference']"
      ))
      .verify_static(),
      []
    );
  }
}

#[test]
fn bounds_reject_invalid_values_and_inverted_pairs() {
  for ([minimum_field, maximum_field], cases) in [
    (
      [
        "uncore.frequency-khz-minimum",
        "uncore.frequency-khz-maximum",
      ],
      &[
        ("800000", "3000000", 0),
        ("3000000", "800000", 1),
        ("-1", "18446744073709551616.0", 2),
        ("0.5", "inf", 2),
      ][..],
    ),
    (
      [
        "cpu.pstate-min-performance-percent",
        "cpu.pstate-max-performance-percent",
      ],
      &[
        ("0", "100", 0),
        ("100", "100", 0),
        ("-1", "101", 2),
        ("0.5", "nan", 2),
        ("'low'", "true", 2),
        ("90", "10", 1),
      ],
    ),
  ] {
    for (minimum, maximum, errors) in cases {
      let input =
        format!("{minimum_field}={minimum}\n{maximum_field}={maximum}");
      let diagnostics = rule_config(&input).verify_static();
      assert_eq!(diagnostics.len(), *errors, "{input}");
      assert!(diagnostics.iter().all(|diagnostic| {
        [minimum_field, maximum_field].contains(&diagnostic.field.as_str())
      }));
    }
  }
}

#[test]
fn loading_rejects_invalid_charge_threshold_literals() {
  for field in ["power.charge-threshold-start", "power.charge-threshold-end"] {
    for value in ["-1", "101", "0.5", "nan", "inf", "'80'", "true", "[]"] {
      let error = load_error(&format!("{field}={value}"));
      assert!(error.contains(field), "{error}");
    }
  }
  for (start, end) in [("0", "100"), ("100", "0"), ("'$cpu-temperature'", "80")]
  {
    load_rule(&format!(
      "power.charge-threshold-start={start}\npower.charge-threshold-end={end}"
    ))
    .unwrap();
  }
}

#[test]
fn loading_rejects_literal_non_boolean_conditions() {
  for condition in ["0", "1", "'true'", "[]", "[true]"] {
    let error = load_error(&format!("if={condition}"));
    assert!(error.contains("priority 1"), "{error}");
    assert!(error.contains("if: condition must be a boolean"), "{error}");
  }
  for condition in ["true", "false", "'?discharging'"] {
    load_rule(&format!("if={condition}")).unwrap();
  }
}

#[test]
fn loading_validates_expression_results_by_field() {
  for (field, expression) in [
    ("if", "{value=1,plus=1}"),
    ("cpu.turbo", "{value=1,minus=1}"),
    ("cpu.governor", "{value=1,plus=1}"),
    ("cpu.energy-performance-preference", "{value=255,plus=1}"),
    ("cpu.energy-performance-preference", "{value=1,divide=2}"),
    ("cpu.for", "[{value=0,minus=1}]"),
    ("cpu.for", "{value=1,plus=1}"),
    ("usb.for", "[{value=1,plus=1}]"),
    ("usb.for", "{value=1,plus=1}"),
    ("if", "'$cpu-temperature'"),
    ("cpu.turbo", "'$cpu-temperature'"),
    ("cpu.governor", "'?frequency-available'"),
    ("cpu.frequency-mhz-minimum", "'?discharging'"),
    ("power.charge-threshold-end", "'$power-profile-preference'"),
    ("cpu.for", "['$power-profile-preference']"),
    ("usb.for", "['%cpu-core-count']"),
  ] {
    let error = load_error(&format!("{field}={expression}"));
    assert!(error.contains(field), "{error}");
  }
  load_rule(
    r"cpu.for=[{value=1,minus=1}]
cpu.energy-performance-preference={value=250,plus=5}
usb.for=[{if='?discharging',then='usb1',else='usb2'}]",
  )
  .unwrap();
  load_rule(
    r"cpu.for={if='?discharging',then=[0],else=[1]}
cpu.energy-performance-preference={first-available-energy-performance-preference=['balance_power']}
usb.for={if='?discharging',then=['usb1'],else=['usb2']}",
  )
  .unwrap();
}

#[test]
fn loading_checks_bounds_of_constant_arithmetic() {
  for (field, expression) in [
    ("power.charge-threshold-end", "{value=50,plus=60}"),
    ("vm.dirty-ratio", "{value=1,divide=2}"),
    ("audio.timeout-seconds", "{value=0,minus=1}"),
    ("cpu.frequency-mhz-minimum", "{value=0,minus=1}"),
    ("usb.autosuspend-delay-seconds", "{value=1e16,multiply=2}"),
    ("gpu.panel-power-savings", "{value=3,plus=2}"),
  ] {
    let error = load_error(&format!("{field}={expression}"));
    assert!(error.contains(field), "{error}");
  }
  let error = load_error(
    "cpu.frequency-mhz-minimum={value=1000,plus=1}\ncpu.\
     frequency-mhz-maximum=1000",
  );
  assert!(error.contains("exceeds maximum"), "{error}");
  load_rule(
    r"power.charge-threshold-end={value=50,plus=50}
cpu.frequency-mhz-minimum={value=999,plus=1}
cpu.frequency-mhz-maximum=1000
audio.timeout-seconds={value='$cpu-temperature',minus=1}",
  )
  .unwrap();
}

#[test]
fn loading_checks_hugepage_modes() {
  for (field, invalid) in [
    ("vm.transparent-hugepages", "defer"),
    ("vm.transparent-hugepage-defrag", "enabled"),
  ] {
    let error = load_error(&format!("{field}='{invalid}'"));
    assert!(error.contains(field), "{error}");
  }
  for (mode, defrag) in [
    ("always", "always"),
    ("madvise", "defer"),
    ("never", "defer+madvise"),
    ("always", "madvise"),
    ("always", "never"),
  ] {
    load_rule(&format!(
      "vm.transparent-hugepages='{mode}'\nvm.transparent-hugepage-defrag='\
       {defrag}'"
    ))
    .unwrap();
  }
}

#[test]
fn loading_checks_numeric_limits() {
  let u64_maximum = "18446744073709549568.0";
  let u64_overflow = "18446744073709551616.0";
  for (field, maximum, overflow) in [
    ("cpu.dma-latency-us", "2147483647", "2147483648"),
    ("cpu.pm-qos-resume-latency-us", u64_maximum, u64_overflow),
    ("disk.readahead-kib", u64_maximum, u64_overflow),
    ("disk.apm", "255", "256"),
    ("disk.spindown", "255", "256"),
    ("audio.timeout-seconds", u64_maximum, u64_overflow),
    (
      "usb.autosuspend-delay-seconds",
      "18446744073709548.0",
      "18446744073709552.0",
    ),
    ("gpu.panel-power-savings", "4", "5"),
    ("vm.dirty-bytes", u64_maximum, u64_overflow),
    ("vm.dirty-background-bytes", u64_maximum, u64_overflow),
    ("vm.dirty-ratio", "100", "101"),
    ("vm.dirty-background-ratio", "100", "101"),
  ] {
    for invalid in ["-1", "0.5", "nan", "inf", "true", "'10'", "[]", overflow] {
      let error = load_error(&format!("{field}={invalid}"));
      assert!(error.contains(field), "{error}");
    }
    for valid in ["0", maximum, "'$cpu-temperature'"] {
      load_rule(&format!("{field}={valid}")).unwrap();
    }
  }
  load_rule("cpu.pm-qos-resume-latency-us='n/a'").unwrap();
}

#[test]
fn loading_rejects_conflicting_literal_vm_limits() {
  for (bytes, ratio) in [
    ("vm.dirty-bytes", "vm.dirty-ratio"),
    ("vm.dirty-background-bytes", "vm.dirty-background-ratio"),
  ] {
    let error = load_error(&format!("{bytes}=0\n{ratio}=0"));
    assert!(error.contains(bytes) && error.contains(ratio), "{error}");
    for (byte_value, ratio_value) in
      [("0", "'$cpu-temperature'"), ("'$cpu-temperature'", "0")]
    {
      load_rule(&format!("{bytes}={byte_value}\n{ratio}={ratio_value}"))
        .unwrap();
    }
  }
}

#[test]
fn loading_rejects_wrong_action_types_and_preserves_dynamic_values() {
  for (field, invalid, valid) in [
    ("cpu.governor", "true", "'powersave'"),
    ("cpu.energy-perf-bias", "6", "'6'"),
    ("cpu.turbo", "'true'", "true"),
    ("vm.transparent-hugepages", "[]", "'madvise'"),
    ("vm.transparent-hugepage-defrag", "0", "'defer'"),
    ("disk.scheduler", "false", "'none'"),
    ("disk.alpm", "1", "'min_power'"),
    ("usb.autosuspend", "1", "false"),
    ("audio.reset-controller", "[]", "true"),
    ("gpu.radeon-powersave", "true", "'dynpm'"),
    ("power.platform-profile", "0", "'balanced'"),
  ] {
    let error = load_error(&format!("{field}={invalid}"));
    assert!(error.contains(field), "{error}");
    assert!(error.contains("expected"), "{error}");
    load_rule(&format!("{field}={valid}")).unwrap();
  }
  load_rule(
    "cpu.turbo='?discharging'\ncpu.governor={first-available-governor=['\
     powersave','schedutil']}",
  )
  .unwrap();
}

#[test]
fn cpu_online_requires_an_explicit_selector() {
  let error = load_error("cpu.online = false");
  assert!(
    error.contains("requires an explicit cpu.for selector"),
    "{error}"
  );
}

#[test]
fn loading_rejects_invalid_literal_frequencies() {
  for value in ["-1", "0", "nan", "inf", "'fast'", "true", "[]"] {
    let error = load_error(&format!("cpu.frequency-mhz-minimum={value}"));
    assert!(error.contains("cpu.frequency-mhz-minimum"), "{error}");
  }
  let error = load_error(
    "cpu.frequency-mhz-minimum=2000\ncpu.frequency-mhz-maximum=1000",
  );
  assert!(error.contains("exceeds maximum"), "{error}");
}

#[test]
fn frequency_verification_uses_khz_rounding_and_defers_dynamic_values() {
  for fields in [
    "cpu.frequency-mhz-minimum=1000.0004\ncpu.frequency-mhz-maximum=1000",
    "cpu.frequency-mhz-minimum='$cpu-frequency-minimum'",
  ] {
    assert_eq!(rule_config(fields).verify_static(), []);
  }
}

#[test]
fn loading_checks_epp_types_and_integer_syntax() {
  for value in [
    "'1.0'", "'1e2'", "'-1'", "'256'", "true", "false", "[]", "[0]", "0.5",
    "256", "nan", "inf",
  ] {
    let error =
      load_error(&format!("cpu.energy-performance-preference={value}"));
    assert!(
      error.contains("cpu.energy-performance-preference"),
      "{error}"
    );
  }
  for value in [
    "0",
    "255",
    "'0'",
    "'255'",
    "'010'",
    "'balance_power'",
    "'$cpu-temperature'",
  ] {
    load_rule(&format!("cpu.energy-performance-preference={value}")).unwrap();
  }
}

#[test]
fn reports_duplicate_rule_names_and_priorities() {
  let config: DaemonConfig = toml::from_str(
    r#"
[[rule]]
name = "base"
priority = 1
[[rule]]
name = "base"
priority = 2
[[rule]]
name = "boost"
priority = 2
"#,
  )
  .unwrap();
  let diagnostics = config.verify_rule_identities();
  assert_eq!(diagnostics.len(), 2);
  assert_eq!(diagnostics[0].rule, "base");
  assert_eq!(diagnostics[0].field, "name");
  assert_eq!(diagnostics[1].rule, "boost");
  assert_eq!(diagnostics[1].field, "priority");
  assert!(diagnostics[1].message.contains("base"));
  let error = config
    .verify_static()
    .iter()
    .map(ToString::to_string)
    .collect::<String>();
  assert!(error.contains("name is also used"));
  assert!(error.contains("priority is also used"));
}

#[test]
fn validates_results_of_constant_conditionals() {
  let diagnostics = rule_config(
    "cpu.for={if=true,then=[{maximum=[0,4294967296]}],else=[]}\ncpu.\
     frequency-mhz-minimum={if={value=2,is-more-than=1},then={maximum=[3000,\
     4000]},else=0}\ncpu.frequency-mhz-maximum={minimum=[1000,2000]}\nusb.\
     for={if=true,then=[1],else=['valid']}\nusb.autosuspend={if=true,then='\
     wrong',else=false}",
  )
  .verify_static();
  for field in [
    "cpu.for[0]",
    "cpu.frequency-mhz-minimum",
    "usb.for[0]",
    "usb.autosuspend",
  ] {
    assert!(has_error(&diagnostics, field), "{field}: {diagnostics:?}");
  }
}

#[test]
fn unreachable_branches_do_not_trigger_errors() {
  for fields in [
    r"cpu.pm-qos-resume-latency-us = { if = true, then = 'n/a', else = -1 }
[rule.cpu.frequency-mhz-minimum]
if = false
then = { value = 1, divide = 0 }
else = { minimum = [800, 900] }",
    r"[rule.cpu.frequency-mhz-minimum]
if = true
then = '$cpu-temperature'
else = { load-average-since = 3 }",
  ] {
    let diagnostics = rule_config(fields).verify_static();
    assert!(
      diagnostics
        .iter()
        .all(|diagnostic| diagnostic.severity != Severity::Error),
      "{diagnostics:?}"
    );
  }
}

#[test]
fn constant_conditions_warn_and_shadowing_respects_priority_and_coverage() {
  let config: DaemonConfig = toml::from_str(
    r"[[rule]]
name='low'
priority=1
cpu.turbo=false
[[rule]]
name='high'
priority=3
if={not=false}
cpu.turbo=true
[[rule]]
name='partial'
priority=2
cpu.turbo=false
audio.timeout-seconds=10
[[rule]]
name='never'
priority=4
if={any=[false,{value=2,is-less-than=1}]}
cpu.turbo=true",
  )
  .unwrap();
  let diagnostics = config.verify_static();
  let reported = |rule: &str, message: &str| {
    diagnostics.iter().any(|diagnostic| {
      diagnostic.rule == rule && diagnostic.message.contains(message)
    })
  };
  assert!(reported("high", "always evaluates to true"));
  assert!(reported("never", "never matches"));
  assert!(reported("low", "shadowed"));
  assert!(!reported("partial", "shadowed"));
}

#[test]
fn conditions_with_telemetry_warn_only_when_the_result_is_fixed() {
  for (condition, warning) in [
    ("{value=false,and='?discharging'}", Some("never matches")),
    (
      "{is-unset=[{if=false,then=1}]}",
      Some("always evaluates to true"),
    ),
    ("{is-unset=['$cpu-temperature']}", None),
  ] {
    let diagnostics = rule_config(&format!("if={condition}")).verify_static();
    assert_eq!(diagnostics.len(), usize::from(warning.is_some()));
    if let Some(warning) = warning {
      assert_eq!(diagnostics[0].severity, Severity::Warning);
      assert!(diagnostics[0].message.contains(warning), "{condition}");
    }
  }
}

#[test]
fn warns_about_zero_or_overlong_duration_windows() {
  for window in ["0s", "49m31s", "1h"] {
    let diagnostics = rule_config(&format!(
      "cpu.frequency-mhz-minimum={{cpu-usage-since='{window}'}}"
    ))
    .verify_static();
    assert_eq!(diagnostics.len(), 1, "{window}: {diagnostics:?}");
    assert_eq!(diagnostics[0].severity, Severity::Warning);
  }
  for window in ["500ms", "1s", "30s", "60s", "100s", "5m", "49m30s"] {
    let diagnostics = rule_config(&format!(
      "cpu.frequency-mhz-minimum={{load-average-since='{window}'}}"
    ))
    .verify_static();
    assert!(diagnostics.is_empty(), "{window}: {diagnostics:?}");
  }
}

#[test]
fn duration_windows_require_non_negative_elapsed_units() {
  for (window, duration) in [
    ("10sec", Duration::from_secs(10)),
    ("1h30m", Duration::from_mins(90)),
    ("1.5s", Duration::from_millis(1500)),
  ] {
    assert_eq!(
      constant_duration(&Expression::String(window.into())),
      Some(duration),
      "{window}"
    );
  }
  for window in ["1d", "1w", "1M", "-1s"] {
    let diagnostics = rule_config(&format!(
      "cpu.frequency-mhz-minimum={{cpu-usage-since='{window}'}}"
    ))
    .verify_static();
    assert!(has_error(&diagnostics, "cpu.frequency-mhz-minimum"));
    assert_eq!(constant_duration(&Expression::String(window.into())), None);
  }
}

#[test]
fn rejects_non_string_dynamic_duration_results() {
  for duration in [
    "'%cpu-core-count'",
    "{value='%cpu-core-count',plus=1}",
    "{if='?discharging',then=1,else=2}",
    "'?discharging'",
  ] {
    for operator in ["cpu-usage-since", "load-average-since"] {
      let fields =
        format!("cpu.frequency-mhz-minimum={{{operator}={duration}}}");
      let diagnostics = rule_config(&fields).verify_static();
      assert!(
        has_error(&diagnostics, "cpu.frequency-mhz-minimum"),
        "{fields}: {diagnostics:?}"
      );
    }
  }
  let diagnostics = rule_config(
    "cpu.frequency-mhz-minimum={cpu-usage-since={if='?discharging',then='1s',\
     else='2s'}}",
  )
  .verify_static();
  assert!(diagnostics.is_empty(), "{diagnostics:?}");
}

#[test]
fn reporting_fails_only_on_error_diagnostics() {
  let config = rule_config("");
  let rule = &config.rules[0];
  let warning = Diagnostic::warning(rule, "cpu.turbo", "unsupported");
  report(vec![warning.clone()]).unwrap();

  let error = report(vec![
    warning,
    Diagnostic::error(rule, "cpu.governor", "unavailable"),
  ])
  .unwrap_err()
  .to_string();
  assert!(error.contains("cpu.governor: unavailable"), "{error}");
  assert!(!error.contains("cpu.turbo"), "{error}");
}

#[test]
fn pure_numeric_failures_are_reported_once() {
  for setting in [
    "cpu.pstate-max-performance-percent=nan",
    "uncore.frequency-khz-maximum=inf",
    "power.charge-threshold-start=nan",
    "cpu.frequency-mhz-minimum={value=1,divide=0}",
  ] {
    let (field, _) = setting.split_once('=').unwrap();
    let diagnostics = rule_config(setting).verify_static();
    assert_eq!(diagnostics.len(), 1, "{setting}: {diagnostics:?}");
    assert_eq!(diagnostics[0].severity, Severity::Error);
    assert_eq!(diagnostics[0].field, field);
  }
}
