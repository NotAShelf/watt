use misstep::{
  bail,
  ensure,
};

use super::Expression;
use crate::eval::{
  Evaluated,
  Evaluation,
  Evaluator,
  evaluate,
};

/// Constant expression results. Telemetry-dependent expressions are `Unknown`.
#[derive(Debug, PartialEq)]
pub(super) enum Constant<'a> {
  Unknown,
  Unset,
  Boolean(bool),
  Number(f64),
  String(&'a str),
  List(Vec<Self>),
}

impl Constant<'_> {
  pub(super) const fn kind(&self) -> Option<&'static str> {
    match self {
      Self::Boolean(_) => Some("boolean"),
      Self::Number(_) => Some("number"),
      Self::String(_) => Some("string"),
      Self::List(_) => Some("list"),
      Self::Unknown | Self::Unset => None,
    }
  }
}

pub(super) fn analyze(
  expression: &Expression,
) -> misstep::Result<Constant<'_>> {
  let mut analyzer = Analyzer {
    remaining: 256,
    depth:     0,
  };
  Ok(match analyzer.eval(expression)? {
    Evaluated::Value(value) => value,
    Evaluated::Unset => Constant::Unset,
    Evaluated::Unknown => Constant::Unknown,
  })
}

pub(super) fn number(expression: &Expression) -> misstep::Result<Option<f64>> {
  match analyze(expression)? {
    Constant::Unknown | Constant::Unset => Ok(None),
    value => Analyzer::into_number(value).map(Some),
  }
}

pub(super) fn boolean(expression: &Expression) -> Option<bool> {
  match analyze(expression).ok()? {
    Constant::Boolean(value) => Some(value),
    _ => None,
  }
}

pub(super) fn active_expression(
  mut expression: &Expression,
) -> Option<&Expression> {
  for _ in 0..64 {
    let Expression::IfElse {
      condition,
      consequence,
      alternative,
    } = expression
    else {
      return Some(expression);
    };
    expression = if boolean(condition)? {
      consequence
    } else {
      alternative.as_deref()?
    };
  }
  None
}

pub(super) fn strings(expression: &Expression) -> Option<Vec<&str>> {
  let Constant::List(values) = analyze(expression).ok()? else {
    return None;
  };
  values
    .into_iter()
    .map(|value| {
      match value {
        Constant::String(value) => Some(value),
        _ => None,
      }
    })
    .collect()
}

struct Analyzer {
  remaining: usize,
  depth:     usize,
}

impl<'a> Evaluator<'a> for Analyzer {
  type Value = Constant<'a>;

  fn eval(&mut self, expression: &'a Expression) -> Evaluation<Constant<'a>> {
    if self.remaining == 0 || self.depth >= 64 {
      return Ok(Evaluated::Unknown);
    }
    self.remaining -= 1;
    self.depth += 1;
    let result = evaluate(expression, self);
    self.depth -= 1;
    result
  }

  fn leaf(&mut self, expression: &'a Expression) -> Evaluation<Constant<'a>> {
    let value = match expression {
      Expression::Boolean(value) => Constant::Boolean(*value),
      Expression::Number(value) => {
        ensure!(value.is_finite(), "constant number is non-finite");
        Constant::Number(*value)
      },
      Expression::String(value) => Constant::String(value),
      _ => return Ok(Evaluated::Unknown),
    };
    Ok(Evaluated::Value(value))
  }

  fn boolean(value: bool) -> Constant<'a> {
    Constant::Boolean(value)
  }

  fn number(value: f64) -> Constant<'a> {
    Constant::Number(value)
  }

  fn list(values: Vec<Constant<'a>>) -> Constant<'a> {
    Constant::List(values)
  }

  fn into_boolean(value: Constant<'a>) -> misstep::Result<bool> {
    match value {
      Constant::Boolean(value) => Ok(value),
      _ => bail!("expected boolean operand"),
    }
  }

  fn into_number(value: Constant<'a>) -> misstep::Result<f64> {
    match value {
      Constant::Number(value) => Ok(value),
      _ => bail!("expected number operand"),
    }
  }

  #[expect(clippy::float_cmp, reason = "is-equal without leeway is exact")]
  fn equal(a: Constant<'a>, b: Constant<'a>) -> misstep::Result<bool> {
    match (a, b) {
      (Constant::Number(a), Constant::Number(b)) => Ok(a == b),
      (Constant::String(a), Constant::String(b)) => Ok(a == b),
      _ => bail!("is-equal compares two numbers or two strings"),
    }
  }

  fn empty_extrema(_name: &str) -> Evaluation<Constant<'a>> {
    bail!("minimum/maximum requires at least one expression");
  }

  fn list_fits(&self, len: usize) -> bool {
    len <= self.remaining
  }
}
