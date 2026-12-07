//! `is-equal` on strings, which lets rules test `$power-profile-preference`.

use std::collections::HashSet;

use super::{
  DaemonConfig,
  EvalState,
  Expression,
  PowerProfile,
  test_support::with_cpu_state,
  verify::Severity,
};

fn parse(source: &str) -> Expression {
  toml::from_str(source).unwrap()
}

fn with_profile(
  state: &EvalState<'_, '_>,
  profile: PowerProfile,
  test: impl FnOnce(&EvalState<'_, '_>),
) {
  test(&EvalState {
    power_profile_preference: profile,
    context: state.context.clone(),
    ..*state
  });
}

#[test]
fn is_equal_compares_strings() {
  with_cpu_state(&HashSet::new(), |state| {
    for (profile, expected) in [
      (PowerProfile::Performance, true),
      (PowerProfile::Balanced, false),
      (PowerProfile::PowerSaver, false),
    ] {
      with_profile(state, profile, |state| {
        let expression = parse(
          "value = '$power-profile-preference'\nis-equal = 'performance'",
        );
        assert_eq!(
          expression.eval(state).unwrap(),
          Some(Expression::Boolean(expected)),
          "{profile}",
        );
      });
    }
    assert_eq!(
      parse("value = 'a'\nis-equal = 'b'").eval(state).unwrap(),
      Some(Expression::Boolean(false)),
    );
  });
}

#[test]
fn is_equal_without_leeway_compares_numbers_exactly() {
  with_cpu_state(&HashSet::new(), |state| {
    for (source, expected) in [
      ("value = 2\nis-equal = 2", true),
      ("value = 2\nis-equal = 2.000001", false),
      ("value = nan\nis-equal = nan", false),
    ] {
      assert_eq!(
        parse(source).eval(state).unwrap(),
        Some(Expression::Boolean(expected)),
        "{source}",
      );
    }
    // Unset operands still make the comparison unset.
    assert_eq!(
      parse("value = '$cpu-temperature'\nis-equal = 1")
        .eval(state)
        .unwrap(),
      None,
    );
  });
}

#[test]
fn is_equal_rejects_mixed_types_and_leeway_on_strings() {
  with_cpu_state(&HashSet::new(), |state| {
    for source in [
      "value = 2\nis-equal = '2'",
      "value = true\nis-equal = true",
      "value = 'a'\nis-equal = 'a'\nleeway = 1",
    ] {
      assert!(parse(source).eval(state).is_err(), "{source}");
    }
  });
}

#[test]
fn is_equal_serializes_without_an_absent_leeway() {
  #[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug)]
  struct Document {
    expression: Expression,
  }
  let document = Document {
    expression: parse("value = 'x'\nis-equal = 'y'"),
  };
  let text = toml::to_string(&document).unwrap();
  assert!(!text.contains("leeway"), "{text}");
  assert_eq!(toml::from_str::<Document>(&text).unwrap(), document);
}

fn verify(condition: &str) -> Vec<(Severity, String)> {
  let config: DaemonConfig = toml::from_str(&format!(
    "[[rule]]\nname = 'test'\npriority = 1\nif = {condition}\ncpu.governor = \
     'powersave'\n"
  ))
  .unwrap();
  config
    .verify_static()
    .into_iter()
    .map(|diagnostic| (diagnostic.severity, diagnostic.message))
    .collect()
}

#[test]
fn verifier_accepts_string_equality_and_rejects_mismatches() {
  assert_eq!(
    verify("{ is-equal = 'performance', value = '$power-profile-preference' }"),
    vec![],
  );
  assert_eq!(
    verify("{ is-equal = 3, value = '$cpu-temperature' }"),
    vec![]
  );
  for condition in [
    "{ is-equal = 1, value = '$power-profile-preference' }",
    "{ is-equal = 'a', value = 'a', leeway = 1 }",
    "{ is-equal = true, value = true }",
  ] {
    let diagnostics = verify(condition);
    assert!(
      diagnostics
        .iter()
        .any(|(severity, _)| *severity == Severity::Error),
      "{condition}: {diagnostics:?}",
    );
  }
}

#[test]
fn verifier_warns_about_unknown_profile_names() {
  let diagnostics =
    verify("{ is-equal = 'powersaver', value = '$power-profile-preference' }");
  assert!(
    diagnostics.iter().any(|(severity, message)| {
      *severity == Severity::Warning && message.contains("'powersaver'")
    }),
    "{diagnostics:?}",
  );
  for name in ["performance", "balanced", "power-saver"] {
    assert_eq!(
      verify(&format!(
        "{{ is-equal = '{name}', value = '$power-profile-preference' }}"
      )),
      vec![],
      "{name}",
    );
  }
}
