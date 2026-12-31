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
    value: Box<Self>,
  },
  IsEnergyPerformancePreferenceAvailable {
    #[serde(rename = "is-energy-performance-preference-available")]
    value: Box<Self>,
  },
  IsEnergyPerfBiasAvailable {
    #[serde(rename = "is-energy-perf-bias-available")]
    value: Box<Self>,
  },
  IsPlatformProfileAvailable {
    #[serde(rename = "is-platform-profile-available")]
    value: Box<Self>,
  },
  IsChassisType {
    #[serde(rename = "is-chassis-type")]
    value: Box<Self>,
  },

  FirstAvailableGovernor {
    #[serde(rename = "first-available-governor")]
    values: Vec<Self>,
  },
  FirstAvailableEnergyPerformancePreference {
    #[serde(rename = "first-available-energy-performance-preference")]
    values: Vec<Self>,
  },
  FirstAvailableEnergyPerfBias {
    #[serde(rename = "first-available-energy-perf-bias")]
    values: Vec<Self>,
  },
  FirstAvailablePlatformProfile {
    #[serde(rename = "first-available-platform-profile")]
    values: Vec<Self>,
  },

  IsDriverLoaded {
    #[serde(rename = "is-driver-loaded")]
    value: Box<Self>,
  },

  IsBatteryAvailable {
    #[serde(rename = "is-battery-available")]
    value: Box<Self>,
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
    duration: Box<Self>,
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
    duration: Box<Self>,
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

  List(Vec<Self>),

  // NUMBER OPERATIONS
  Plus {
    #[serde(rename = "value")]
    a: Box<Self>,
    #[serde(rename = "plus")]
    b: Box<Self>,
  },
  Minus {
    #[serde(rename = "value")]
    a: Box<Self>,
    #[serde(rename = "minus")]
    b: Box<Self>,
  },
  Multiply {
    #[serde(rename = "value")]
    a: Box<Self>,
    #[serde(rename = "multiply")]
    b: Box<Self>,
  },
  Power {
    #[serde(rename = "value")]
    a: Box<Self>,
    #[serde(rename = "power")]
    b: Box<Self>,
  },
  Divide {
    #[serde(rename = "value")]
    a: Box<Self>,
    #[serde(rename = "divide")]
    b: Box<Self>,
  },

  LessThan {
    #[serde(rename = "value")]
    a: Box<Self>,
    #[serde(rename = "is-less-than")]
    b: Box<Self>,
  },
  MoreThan {
    #[serde(rename = "value")]
    a: Box<Self>,
    #[serde(rename = "is-more-than")]
    b: Box<Self>,
  },

  Minimum {
    #[serde(rename = "minimum")]
    numbers: Vec<Self>,
  },
  Maximum {
    #[serde(rename = "maximum")]
    numbers: Vec<Self>,
  },

  // BOOLEAN OPERATIONS
  IfElse {
    #[serde(rename = "if")]
    condition:   Box<Self>,
    #[serde(rename = "then")]
    consequence: Box<Self>,
    #[serde(default, rename = "else", skip_serializing_if = "is_default")]
    alternative: Option<Box<Self>>,
  },

  IsUnset {
    #[serde(rename = "is-unset")]
    a: Box<Self>,
  },

  And {
    #[serde(rename = "value")]
    a: Box<Self>,
    #[serde(rename = "and")]
    b: Box<Self>,
  },
  Or {
    #[serde(rename = "value")]
    a: Box<Self>,
    #[serde(rename = "or")]
    b: Box<Self>,
  },

  All {
    all: Vec<Self>,
  },
  Any {
    any: Vec<Self>,
  },

  Not {
    not: Box<Self>,
  },

  // OTHER OPERATIONS
  Equal {
    #[serde(rename = "value")]
    a:      Box<Self>,
    #[serde(rename = "is-equal")]
    b:      Box<Self>,
    /// Numbers only: match when `value` is strictly within this distance of
    /// `is-equal`. Without it, numbers must be equal exactly and strings
    /// compare by content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    leeway: Option<Box<Self>>,
  },
}

impl Expression {
  /// # Errors
  ///
  /// Returns an error unless this is a [`Self::Number`].
  pub fn try_into_number(self) -> misstep::Result<f64> {
    let Self::Number(number) = self else {
      bail!("tried to cast '{self:?}' to a number, failed")
    };

    Ok(number)
  }

  /// # Errors
  ///
  /// Returns an error unless this is a [`Self::Boolean`].
  pub fn try_into_boolean(self) -> misstep::Result<bool> {
    let Self::Boolean(boolean) = self else {
      bail!("tried to cast '{self:?}' to a boolean, failed")
    };

    Ok(boolean)
  }

  /// # Errors
  ///
  /// Returns an error unless this is a [`Self::String`].
  pub fn try_into_string(self) -> misstep::Result<String> {
    let Self::String(string) = self else {
      bail!("tried to cast '{self:?}' to a string, failed")
    };

    Ok(string)
  }

  /// # Errors
  ///
  /// Returns an error unless this is a [`Self::List`].
  pub fn try_into_list(self) -> misstep::Result<Vec<Self>> {
    let Self::List(list) = self else {
      bail!("tried to cast '{self:?}' to a list, failed")
    };

    Ok(list)
  }
}
