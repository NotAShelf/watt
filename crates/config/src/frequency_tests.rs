use std::{
  collections::HashSet,
  sync::Arc,
};

use super::{
  test_support::with_cpu_state,
  *,
};

fn frequency(mhz: f64) -> cpu::frequency::Frequency {
  cpu::frequency::Frequency::from_mhz(mhz).expect("valid test frequency")
}

#[test]
fn battery_rule_uses_hardware_minimum_when_frequency_is_supported() {
  let available_cpu = Arc::new(cpu::Cpu {
    number: 0,
    frequency_control: true,
    frequency: Some(frequency(1000.0)),
    frequency_minimum: Some(frequency(702.4)),
    frequency_maximum: Some(frequency(3504.0)),
    ..cpu::Cpu::default()
  });
  let unavailable_cpu = Arc::new(cpu::Cpu {
    number: 6,
    ..cpu::Cpu::default()
  });
  let cpus =
    HashSet::from([Arc::clone(&available_cpu), Arc::clone(&unavailable_cpu)]);
  with_cpu_state(&cpus, |state| {
    let config = DaemonConfig::load_from(None).expect("load default config");
    let rule = config
      .rules
      .iter()
      .find(|rule| rule.name == "battery-balanced")
      .expect("default battery-balanced rule");

    let (deltas, _) = rule
      .cpu
      .eval_with_prior(state, None)
      .expect("evaluate CPU deltas");

    assert_eq!(
      deltas
        .get(&available_cpu)
        .and_then(|delta| delta.frequency_minimum.as_ref())
        .map(|setting| setting.value.as_khz()),
      Some(702_400)
    );
    assert_eq!(
      deltas
        .get(&unavailable_cpu)
        .and_then(|delta| delta.frequency_minimum.as_ref()),
      None
    );
  });
}

#[test]
fn cpu_selectors_validate_indices_and_treat_lists_as_sets() {
  let cpu = Arc::new(cpu::Cpu::default());
  let cpus = HashSet::from([Arc::clone(&cpu)]);
  with_cpu_state(&cpus, |state| {
    for number in [
      -1.0,
      0.5,
      f64::from(u32::MAX) + 1.0,
      f64::NAN,
      f64::INFINITY,
    ] {
      let rule = CpusDelta {
        for_: Some(Expression::List(vec![Expression::Number(number)])),
        governor: Some(Expression::String("performance".into())),
        ..CpusDelta::default()
      };
      assert!(
        rule.eval_with_prior(state, None).is_err(),
        "accepted CPU selector {number}"
      );
    }
    let rule = CpusDelta {
      for_: Some(Expression::List(vec![
        Expression::Number(0.0),
        Expression::Number(0.0),
      ])),
      governor: Some(Expression::String("performance".into())),
      turbo: Some(Expression::Boolean(false)),
      ..CpusDelta::default()
    };
    let (deltas, global) = rule.eval_with_prior(state, None).unwrap();
    assert_eq!(deltas.len(), 1);
    assert_eq!(
      deltas[&cpu]
        .governor
        .as_ref()
        .map(|setting| setting.value.as_str()),
      Some("performance")
    );
    assert_eq!(global.turbo.map(|setting| setting.value), Some(false));

    let empty = CpusDelta {
      for_: Some(Expression::List(vec![])),
      ..rule
    };
    let (deltas, global) = empty.eval_with_prior(state, None).unwrap();
    assert!(deltas.is_empty());
    assert_eq!(global.turbo.map(|setting| setting.value), Some(false));
  });
}

#[test]
fn resume_latency_rules_reject_unrepresentable_values() {
  let cpus = HashSet::from([Arc::new(cpu::Cpu::default())]);
  with_cpu_state(&cpus, |state| {
    for value in [-1.0, 0.5, 2.0_f64.powi(64), f64::NAN, f64::INFINITY] {
      let rule = CpusDelta {
        pm_qos_resume_latency_us: Some(Expression::Number(value)),
        ..CpusDelta::default()
      };
      assert!(
        rule.eval_with_prior(state, None).is_err(),
        "accepted resume latency {value}"
      );
    }
    for (expression, expected) in [
      (Expression::Number(0.0), "0"),
      (Expression::Number(100.0), "100"),
      (Expression::String("n/a".into()), "n/a"),
    ] {
      let rule = CpusDelta {
        pm_qos_resume_latency_us: Some(expression),
        ..CpusDelta::default()
      };
      let (deltas, _) = rule.eval_with_prior(state, None).unwrap();
      assert_eq!(
        deltas
          .values()
          .next()
          .unwrap()
          .pm_qos_resume_latency_us
          .as_ref()
          .map(|setting| setting.value.as_str()),
        Some(expected)
      );
    }
  });
}
