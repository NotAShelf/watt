use misstep::bail;
use serde::{
  Deserialize,
  Serialize,
};

use super::is_default;

mod named {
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

  #[serde(with = "named::frequency_available")]
  #[schemars(with = "String")]
  FrequencyAvailable,

  #[serde(with = "named::turbo_available")]
  #[schemars(with = "String")]
  TurboAvailable,

  #[serde(with = "named::cpu_usage")]
  #[schemars(with = "String")]
  CpuUsage,

  #[serde(with = "named::cpu_usage_volatility")]
  #[schemars(with = "String")]
  CpuUsageVolatility,

  CpuUsageSince {
    #[serde(rename = "cpu-usage-since")]
    duration: Box<Expression>,
  },

  #[serde(with = "named::cpu_temperature")]
  #[schemars(with = "String")]
  CpuTemperature,

  #[serde(with = "named::cpu_temperature_volatility")]
  #[schemars(with = "String")]
  CpuTemperatureVolatility,

  #[serde(with = "named::cpu_idle_seconds")]
  #[schemars(with = "String")]
  CpuIdleSeconds,

  #[serde(with = "named::cpu_frequency_maximum")]
  #[schemars(with = "String")]
  CpuFrequencyMaximum,

  #[serde(with = "named::cpu_frequency_minimum")]
  #[schemars(with = "String")]
  CpuFrequencyMinimum,

  #[serde(with = "named::cpu_scaling_maximum")]
  #[schemars(with = "String")]
  CpuScalingMaximum,

  #[serde(with = "named::cpu_core_count")]
  #[schemars(with = "String")]
  CpuCoreCount,

  LoadAverageSince {
    #[serde(rename = "load-average-since")]
    duration: Box<Expression>,
  },

  #[serde(with = "named::lid_closed")]
  #[schemars(with = "String")]
  LidClosed,

  #[serde(with = "named::virtual_machine")]
  #[schemars(with = "String")]
  VirtualMachine,

  #[serde(with = "named::hour_of_day")]
  #[schemars(with = "String")]
  HourOfDay,

  #[serde(with = "named::power_supply_charge")]
  #[schemars(with = "String")]
  PowerSupplyCharge,

  #[serde(with = "named::power_supply_discharge_rate")]
  #[schemars(with = "String")]
  PowerSupplyDischargeRate,

  #[serde(with = "named::battery_cycles")]
  #[schemars(with = "String")]
  BatteryCycles,

  #[serde(with = "named::battery_health")]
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

  #[serde(with = "named::discharging")]
  #[schemars(with = "String")]
  Discharging,

  #[serde(with = "named::power_profile_preference")]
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
    leeway: Box<Expression>,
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
