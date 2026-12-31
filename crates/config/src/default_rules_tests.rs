//! The built-in rules that act on the power profile chosen over D-Bus, merged
//! the way the daemon merges them.

use std::{
  collections::HashSet,
  sync::Arc,
};

use watt_platform::{
  cpu::{
    self,
    frequency::Frequency,
  },
  test_support::SystemFixture,
};

use super::{
  DaemonConfig,
  EvalState,
  EvaluatedRule,
  PowerProfile,
  test_support::{
    with_cpu_state,
    with_profile,
  },
};

fn test_cpu() -> Arc<cpu::Cpu> {
  let mhz = |mhz: f64| Frequency::from_mhz(mhz).unwrap();
  let strings = |values: &[&str]| -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
  };
  Arc::new(cpu::Cpu {
    has_cpufreq: true,
    frequency_control: true,
    available_governors: strings(&["performance", "powersave", "schedutil"]),
    frequency: Some(mhz(2000.0)),
    frequency_minimum: Some(mhz(400.0)),
    frequency_maximum: Some(mhz(4700.0)),
    available_epps: strings(&[
      "default",
      "performance",
      "balance_performance",
      "balance_power",
      "power",
    ]),
    ..cpu::Cpu::default()
  })
}

/// What the daemon would apply to the test CPU with the built-in rules: the
/// matching rule names, highest priority first, and the merged EPP and
/// frequency ceiling.
struct Applied {
  rules:             Vec<String>,
  epp:               Option<String>,
  frequency_maximum: Option<f64>,
  platform_profile:  Option<String>,
}

fn apply_default_rules(
  profile: PowerProfile,
  discharging: Option<f64>,
  temperature: f64,
) -> Applied {
  apply_with_choices(
    profile,
    discharging,
    temperature,
    "low-power balanced performance",
  )
}

fn apply_with_choices(
  profile: PowerProfile,
  discharging: Option<f64>,
  temperature: f64,
  choices: &str,
) -> Applied {
  // An Intel laptop without intel_pstate, with ACPI platform profiles.
  let fixture = SystemFixture::new();
  fixture.write(
    "/sys/firmware/acpi/platform_profile_choices",
    format!("{choices}\n"),
  );
  fixture.write(
    "/sys/firmware/acpi/platform_profile",
    format!("{}\n", choices.split_whitespace().next().unwrap()),
  );
  let mut config = DaemonConfig::load_from(None).unwrap();
  config.rules.sort_by_key(|rule| rule.priority);
  let cpu = test_cpu();
  let cpus = HashSet::from([Arc::clone(&cpu)]);
  let mut applied = None;
  with_cpu_state(&cpus, |state| {
    let state = EvalState {
      power_profile_preference: profile,
      discharging: discharging.is_some(),
      power_supply_charge: discharging,
      cpu_temperature: Some(temperature),
      // Long idle, so the idle rules match too and have caps to override.
      cpu_idle_seconds: 600.0,
      context: state.context.clone(),
      ..*state
    };
    let mut actions = EvaluatedRule::empty(&state);
    let mut rules = Vec::new();
    // As system::evaluate_rules: highest priority first, lower fill gaps.
    // Rules needing CPU history fail to evaluate here and are skipped, as
    // the daemon skips a failing rule.
    for rule in config.rules.iter().rev() {
      if let Ok(Some(evaluated)) =
        rule.evaluate_with_prior(&state, Some(&actions))
      {
        actions.merge(evaluated);
        rules.push(rule.name.clone());
      }
    }
    let delta = &actions.cpu[&cpu];
    applied = Some(Applied {
      rules,
      epp: delta
        .energy_performance_preference
        .as_ref()
        .map(|setting| setting.value.clone()),
      frequency_maximum: delta
        .frequency_maximum
        .as_ref()
        .map(|setting| setting.value.as_mhz()),
      platform_profile: actions
        .platform_profile
        .as_ref()
        .map(|setting| setting.value.clone()),
    });
  });
  applied.unwrap()
}

const COOL: f64 = 50.0;

#[test]
fn profile_rules_follow_the_preference() {
  let has = |applied: &Applied, rule: &str| {
    applied.rules.iter().any(|name| name == rule)
  };

  let balanced = apply_default_rules(PowerProfile::Balanced, None, COOL);
  assert!(
    !has(&balanced, "performance-profile"),
    "{:?}",
    balanced.rules
  );
  assert!(
    !has(&balanced, "power-saver-profile"),
    "{:?}",
    balanced.rules
  );
  assert!(has(&balanced, "default-balanced"), "{:?}", balanced.rules);
  // No rule sets it on AC: the daemon restores what it found.
  assert_eq!(balanced.platform_profile, None);

  let performance = apply_default_rules(PowerProfile::Performance, None, COOL);
  assert_eq!(performance.rules[0], "performance-profile");
  assert_eq!(performance.epp.as_deref(), Some("performance"));
  // Lifts extended-idle-power-saving's 1600 MHz cap.
  assert_eq!(performance.frequency_maximum, Some(4700.0));
  assert_eq!(performance.platform_profile.as_deref(), Some("performance"));

  let saver = apply_default_rules(PowerProfile::PowerSaver, None, COOL);
  assert_eq!(saver.rules[0], "power-saver-profile");
  assert_eq!(saver.epp.as_deref(), Some("power"));
  assert_eq!(saver.platform_profile.as_deref(), Some("low-power"));
}

#[test]
fn protective_rules_outrank_the_performance_profile() {
  // Critical battery: its 2000 MHz cap beats the profile's lifted ceiling.
  let critical =
    apply_default_rules(PowerProfile::Performance, Some(0.2), COOL);
  assert_eq!(critical.rules[0], "critical-battery-preservation");
  assert_eq!(critical.epp.as_deref(), Some("power"));
  assert_eq!(critical.frequency_maximum, Some(2000.0));
  assert_eq!(critical.platform_profile.as_deref(), Some("low-power"));

  // Above the critical threshold the profile wins over battery-balanced's
  // 1800 MHz cap.
  let battery = apply_default_rules(PowerProfile::Performance, Some(0.6), COOL);
  assert_eq!(battery.rules[0], "performance-profile");
  assert_eq!(battery.frequency_maximum, Some(4700.0));

  // Overheating beats both profiles.
  for profile in [PowerProfile::Performance, PowerProfile::PowerSaver] {
    let hot = apply_default_rules(profile, None, 90.0);
    assert_eq!(hot.rules[0], "emergency-thermal-protection");
    assert_eq!(hot.epp.as_deref(), Some("power"));
    assert_eq!(hot.frequency_maximum, Some(2000.0));
    assert_eq!(hot.platform_profile.as_deref(), Some("low-power"));
  }
}

#[test]
fn protection_without_low_power_never_selects_performance() {
  for (choices, normal, protected) in [
    (
      "balanced performance",
      Some("performance"),
      Some("balanced"),
    ),
    ("performance", None, None),
  ] {
    let apply = |charge, temperature| {
      apply_with_choices(
        PowerProfile::Performance,
        charge,
        temperature,
        choices,
      )
    };
    assert_eq!(apply(None, COOL).platform_profile.as_deref(), normal);
    for guarded in [apply(None, 90.0), apply(Some(0.2), COOL)] {
      assert_eq!(guarded.platform_profile.as_deref(), protected);
      assert_eq!(guarded.frequency_maximum, Some(2000.0));
    }
  }
}

/// Rules merge per setting, so a rule that outranks the performance profile
/// must set every setting the profile sets, or the profile's value leaks
/// through underneath it.
#[test]
fn protective_rules_set_every_setting_the_performance_profile_sets() {
  let config = DaemonConfig::load_from(None).unwrap();
  let rule = |name: &str| {
    config
      .rules
      .iter()
      .find(|rule| rule.name == name)
      .unwrap_or_else(|| panic!("no rule {name}"))
  };
  let performance = rule("performance-profile");
  for name in [
    "emergency-thermal-protection",
    "critical-battery-preservation",
  ] {
    let protective = rule(name);
    assert!(protective.priority > performance.priority, "{name}");
    for (field, lifted, guarded) in [
      (
        "cpu.energy-performance-preference",
        performance.cpu.energy_performance_preference.is_some(),
        protective.cpu.energy_performance_preference.is_some(),
      ),
      (
        "cpu.energy-perf-bias",
        performance.cpu.energy_perf_bias.is_some(),
        protective.cpu.energy_perf_bias.is_some(),
      ),
      (
        "cpu.governor",
        performance.cpu.governor.is_some(),
        protective.cpu.governor.is_some(),
      ),
      (
        "cpu.frequency-mhz-maximum",
        performance.cpu.frequency_mhz_maximum.is_some(),
        protective.cpu.frequency_mhz_maximum.is_some(),
      ),
      (
        "cpu.turbo",
        performance.cpu.turbo.is_some(),
        protective.cpu.turbo.is_some(),
      ),
      (
        "power.platform-profile",
        performance.power.platform_profile.is_some(),
        protective.power.platform_profile.is_some(),
      ),
    ] {
      assert!(!lifted || guarded, "{name} does not set {field}");
    }
  }
}

/// Without an EPP (acpi-cpufreq, or a passive-mode pstate driver) the
/// "powersave" governor pins every CPU at its minimum frequency; the
/// power-saver profile must keep a scaling governor there instead.
#[test]
fn power_saver_keeps_a_scaling_governor_without_epp() {
  let _fixture = SystemFixture::new();
  let config = DaemonConfig::load_from(None).unwrap();
  let rule = config
    .rules
    .iter()
    .find(|rule| rule.name == "power-saver-profile")
    .unwrap();
  for (available_epps, expected) in [
    (
      vec!["performance".to_owned(), "power".to_owned()],
      "powersave",
    ),
    (vec![], "schedutil"),
  ] {
    let cpu = Arc::new(cpu::Cpu {
      available_epps,
      ..(*test_cpu()).clone()
    });
    let cpus = HashSet::from([Arc::clone(&cpu)]);
    with_cpu_state(&cpus, |state| {
      with_profile(state, PowerProfile::PowerSaver, |state| {
        let evaluated = rule.evaluate_with_prior(state, None).unwrap().unwrap();
        let governor = evaluated.cpu[&cpu].governor.as_ref().unwrap();
        assert_eq!(governor.value, expected);
      });
    });
  }
}
