use std::{
  error,
  fmt,
  hash,
  path::{
    Path,
    PathBuf,
  },
  str,
};

use misstep::{
  OptionExt as _,
  ResultExt as _,
  bail,
  report,
};
use yansi::Paint as _;

use crate::fs;

/// Represents a pattern of path suffixes used to control charge thresholds
/// for different device vendors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerSupplyThresholdConfig {
  pub manufacturer: &'static str,
  pub path_start:   &'static str,
  pub path_end:     &'static str,
}

const POWER_SUPPLY_THRESHOLD_CONFIGS: &[PowerSupplyThresholdConfig] = &[
  PowerSupplyThresholdConfig {
    manufacturer: "Standard",
    path_start:   "charge_control_start_threshold",
    path_end:     "charge_control_end_threshold",
  },
  PowerSupplyThresholdConfig {
    manufacturer: "ASUS",
    path_start:   "charge_control_start_percentage",
    path_end:     "charge_control_end_percentage",
  },
  PowerSupplyThresholdConfig {
    manufacturer: "ThinkPad/Huawei",
    path_start:   "charge_start_threshold",
    path_end:     "charge_stop_threshold",
  },
  PowerSupplyThresholdConfig {
    manufacturer: "Framework",
    path_start:   "charge_behaviour_start_threshold",
    path_end:     "charge_behaviour_end_threshold",
  },
];

/// Represents a power supply that supports charge threshold control.
#[derive(Debug, Clone)]
pub struct PowerSupply {
  pub name: String,
  pub path: PathBuf,

  pub type_:              String,
  pub is_from_peripheral: bool,

  pub charge_state:   Option<String>,
  pub charge_percent: Option<f64>,

  pub cycles: Option<u64>,
  pub health: Option<f64>,

  pub charge_threshold_start: f64,
  pub charge_threshold_end:   f64,

  pub drain_rate_watts: Option<f64>,

  pub threshold_config: Option<PowerSupplyThresholdConfig>,
}

impl PartialEq for PowerSupply {
  fn eq(&self, other: &Self) -> bool {
    self.name == other.name
  }
}

impl Eq for PowerSupply {}

impl hash::Hash for PowerSupply {
  fn hash<H: hash::Hasher>(&self, state: &mut H) {
    self.name.hash(state);
  }
}

impl PowerSupply {
  #[must_use]
  pub fn is_system_battery(&self) -> bool {
    self.type_ == "Battery" && !self.is_from_peripheral
  }

  #[must_use]
  pub fn is_ac(&self) -> bool {
    !self.is_from_peripheral
      && (matches!(
        self.type_.as_str(),
        "Mains"
          | "Wireless"
          | "USB_PD_DRP"
          | "USB_PD"
          | "USB_DCP"
          | "USB_CDP"
          | "USB_ACA"
      ) || self.type_.starts_with("AC")
        || self.type_.contains("ACAD")
        || self.type_.contains("ADP"))
  }
}

impl fmt::Display for PowerSupply {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "power supply '{name}'", name = self.name.yellow())?;

    if let Some(config) = &self.threshold_config {
      write!(
        f,
        " from manufacturer '{manufacturer}'",
        manufacturer = config.manufacturer.green(),
      )?;
    }

    Ok(())
  }
}

const POWER_SUPPLY_PATH: &str = "/sys/class/power_supply";

fn threshold_percentage(value: f64) -> misstep::Result<u8> {
  let percent = (value * 100.0).round();
  // Account for binary rounding when percentages are normalized to 0..=1.
  if !(0.0..=1.0).contains(&value)
    || (value - percent / 100.0).abs() > f64::EPSILON
  {
    bail!(
      "charge threshold must represent an integer percentage from 0 to 100"
    );
  }
  #[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the rounded percentage is in 0..=100"
  )]
  let percent = percent as u8;
  Ok(percent)
}

/// Discovered power supplies and errors from incomplete discovery.
pub type PowerSupplyInventory = fs::Inventory<PowerSupply>;

impl PowerSupplyInventory {
  /// Reads power-supply capabilities and telemetry without changing settings.
  ///
  /// # Errors
  ///
  /// Returns an error if the power-supply sysfs directory is missing or
  /// cannot be opened. Individual scan failures are recorded in the inventory.
  pub fn scan() -> misstep::Result<Self> {
    Self::scan_in(Path::new(POWER_SUPPLY_PATH))
  }

  fn scan_in(root: &Path) -> misstep::Result<Self> {
    log::trace!("detecting power supplies...");
    log::debug!("scanning power supplies in {}", root.display());

    let entries = fs::read_dir(root)
      .context("failed to read power supply entries")?
      .with_context(|| {
        format!("'{}' doesn't exist, are you on linux?", root.display())
      })?;

    let inventory = Self::scan_entries(entries, "power supply", |entry| {
      let Some(path) = fs::canonicalize(entry.path())? else {
        return Ok(None);
      };

      let mut power_supply = PowerSupply {
        name: entry.file_name().to_string_lossy().into_owned(),
        path,
        type_: String::new(),
        charge_state: None,
        charge_percent: None,
        cycles: None,
        health: None,
        charge_threshold_start: 0.0,
        charge_threshold_end: 1.0,
        drain_rate_watts: None,
        is_from_peripheral: false,
        threshold_config: None,
      };

      power_supply
        .scan()
        .with_context(|| format!("failed to scan {power_supply}"))?;

      Ok(Some(power_supply))
    });

    log::trace!(
      "detected {len} power supplies",
      len = inventory.devices.len()
    );

    Ok(inventory)
  }
}

impl PowerSupply {
  /// Lists discovered power supplies, logging individual scan failures.
  ///
  /// # Errors
  ///
  /// Returns an error if the power-supply sysfs directory is missing or
  /// cannot be opened.
  pub fn all() -> misstep::Result<Vec<Self>> {
    let inventory = PowerSupplyInventory::scan()?;
    for failure in &inventory.failures {
      log::warn!("{failure}");
    }
    Ok(inventory.devices)
  }

  /// Reads optional numeric telemetry.
  ///
  /// Power-supply drivers may omit properties, and buggy firmware can expose
  /// temporarily malformed values. Neither case should prevent Watt from
  /// using the remaining properties of the device.
  fn read_telemetry_n<N>(&self, property: &str) -> misstep::Result<Option<N>>
  where
    N: str::FromStr,
    N::Err: error::Error + Send + Sync + 'static,
  {
    let path = self.path.join(property);
    let Some(value) = fs::read(&path)? else {
      return Ok(None);
    };

    match value.parse() {
      Ok(value) => Ok(Some(value)),
      Err(error) => {
        log::warn!(
          "ignoring invalid numeric property '{property}' from {self}: {error}"
        );
        Ok(None)
      },
    }
  }

  fn capacity_ratio(
    &self,
    full_property: &str,
    design_property: &str,
  ) -> misstep::Result<Option<f64>> {
    let full = self.read_telemetry_n::<u32>(full_property)?;
    let design = self.read_telemetry_n::<u32>(design_property)?;

    Ok(
      full
        .zip(design)
        .filter(|(_, design)| *design != 0)
        .map(|(full, design)| f64::from(full) / f64::from(design)),
    )
  }

  fn scan_health(&self) -> misstep::Result<Option<f64>> {
    if let Some(health) = self.read_telemetry_n::<u32>("state_of_health")? {
      return Ok(Some(f64::from(health) / 100.0));
    }

    if let Some(health) =
      self.capacity_ratio("energy_full", "energy_full_design")?
    {
      return Ok(Some(health));
    }

    self.capacity_ratio("charge_full", "charge_full_design")
  }

  fn peripheral_name(name: &str) -> bool {
    [
      "mouse",
      "keyboard",
      "trackpad",
      "gamepad",
      "controller",
      "headset",
      "headphone",
    ]
    .into_iter()
    .any(|word| name.contains(word))
  }

  fn scan(&mut self) -> misstep::Result<()> {
    log::trace!("scanning power supply '{name}'", name = self.name);

    if !self.path.exists() {
      bail!("{self} does not exist");
    }

    self.type_ = {
      let type_path = self.path.join("type");

      fs::read(&type_path)
        .with_context(|| {
          format!("failed to read '{path}'", path = type_path.display())
        })?
        .with_context(|| {
          format!("'{path}' doesn't exist", path = type_path.display())
        })?
    };

    self.is_from_peripheral = 'is_from_peripheral: {
      let name_lower = self.name.to_lowercase();

      log::trace!(
        "power supply '{name}' type: {type_}",
        name = self.name,
        type_ = self.type_
      );

      // peripheral batteries have a "Device" scope
      if fs::read(self.path.join("scope"))
        .with_context(|| format!("failed to read the scope of {self}"))?
        .is_some_and(|scope| scope == "Device")
      {
        break 'is_from_peripheral true;
      }

      if Self::peripheral_name(&name_lower) {
        break 'is_from_peripheral true;
      }

      // Below 10 Wh, a battery is more likely to belong to a peripheral.
      if self
        .read_telemetry_n::<u64>("energy_full")
        .with_context(|| {
          format!("failed to read the max charge {self} can hold")
        })?
        .is_some_and(|energy_full| energy_full < 10_000_000)
      {
        break 'is_from_peripheral true;
      }

      if let Some(model_name) = fs::read(self.path.join("model_name"))
        .with_context(|| format!("failed to read the model name of {self}"))?
      {
        let model_name_lower = model_name.to_lowercase();
        if model_name_lower.contains("bluetooth")
          || model_name_lower.contains("wireless")
          || Self::peripheral_name(&model_name_lower)
        {
          break 'is_from_peripheral true;
        }
      }

      false
    };
    log::debug!(
      "supply {name} is_from_peripheral: {}",
      self.is_from_peripheral,
      name = self.name,
    );

    if self.type_ == "Battery" {
      self.charge_state = fs::read(self.path.join("status"))
        .with_context(|| format!("failed to read {self} charge status"))?;

      self.charge_percent = self
        .read_telemetry_n::<u32>("capacity")
        .with_context(|| format!("failed to read {self} charge percent"))?
        .map(|percent| f64::from(percent) / 100.0);

      self.cycles = self
        .read_telemetry_n::<u64>("cycle_count")
        .with_context(|| format!("failed to read {self} cycle count"))?;

      // `health` is a textual condition such as "Good", not a percentage.
      self.health = self
        .scan_health()
        .with_context(|| format!("failed to read {self} health"))?;

      // Prefer a config with both files, but some drivers only have one.
      self.threshold_config = POWER_SUPPLY_THRESHOLD_CONFIGS
        .iter()
        .find(|config| {
          fs::exists(self.path.join(config.path_start))
            && fs::exists(self.path.join(config.path_end))
        })
        .or_else(|| {
          POWER_SUPPLY_THRESHOLD_CONFIGS.iter().find(|config| {
            fs::exists(self.path.join(config.path_start))
              || fs::exists(self.path.join(config.path_end))
          })
        })
        .copied();

      self.charge_threshold_start =
        if let Some(path) = self.charge_threshold_path_start() {
          fs::read_n::<u32>(path)
            .with_context(|| {
              format!("failed to read {self} charge threshold start")
            })?
            .map_or(0.0, |percent| f64::from(percent) / 100.0)
        } else {
          0.0
        };

      self.charge_threshold_end =
        if let Some(path) = self.charge_threshold_path_end() {
          fs::read_n::<u32>(path)
            .with_context(|| {
              format!("failed to read {self} charge threshold end")
            })?
            .map_or(1.0, |percent| f64::from(percent) / 100.0)
        } else {
          1.0
        };

      self.drain_rate_watts = if let Some(drain) = self
        .read_telemetry_n::<i32>("power_now")
        .with_context(|| format!("failed to read {self} power drain"))?
      {
        Some(f64::from(drain) / 1e6)
      } else {
        let current_ua = self
          .read_telemetry_n::<i32>("current_now")
          .with_context(|| format!("failed to read {self} current"))?;

        let voltage_uv = self
          .read_telemetry_n::<i32>("voltage_now")
          .with_context(|| format!("failed to read {self} voltage"))?;

        current_ua.zip(voltage_uv).map(|(current, voltage)| {
          // Power (W) = Voltage (V) * Current (A)
          // (v / 1e6 V) * (c / 1e6 A) = (v * c / 1e12) W
          f64::from(current) * f64::from(voltage) / 1e12
        })
      };

      log::debug!(
        "power supply '{name}' threshold config: {threshold_config:?}",
        name = self.name,
        threshold_config = self.threshold_config,
      );
    }

    Ok(())
  }

  #[must_use]
  pub fn charge_threshold_path_start(&self) -> Option<PathBuf> {
    self
      .threshold_config
      .map(|config| self.path.join(config.path_start))
      .filter(|path| fs::exists(path))
  }

  #[must_use]
  pub fn charge_threshold_path_end(&self) -> Option<PathBuf> {
    self
      .threshold_config
      .map(|config| self.path.join(config.path_end))
      .filter(|path| fs::exists(path))
  }

  fn set_charge_threshold(
    &self,
    kind: &str,
    path: Option<PathBuf>,
    threshold: f64,
  ) -> misstep::Result<f64> {
    let percent = threshold_percentage(threshold)?;
    let path = path.ok_or_else(|| {
      report!(
        "power supply '{name}' does not support changing the charge {kind} \
         threshold",
        name = self.name,
      )
    })?;
    fs::write(&path, &percent.to_string()).with_context(|| {
      format!("failed to set charge threshold {kind} for {self}")
    })?;
    log::trace!("set battery threshold {kind} for {self} to {percent}%");
    Ok(f64::from(percent) / 100.0)
  }

  /// Sets the charge start threshold as a fraction from `0.0` to `1.0`.
  ///
  /// # Errors
  ///
  /// Returns an error if the fraction does not represent a whole percentage,
  /// is out of range, or the start threshold control cannot be updated.
  pub fn set_charge_threshold_start(
    &mut self,
    charge_threshold_start: f64,
  ) -> misstep::Result<()> {
    self.charge_threshold_start = self.set_charge_threshold(
      "start",
      self.charge_threshold_path_start(),
      charge_threshold_start,
    )?;
    Ok(())
  }

  /// Sets the charge end threshold as a fraction from `0.0` to `1.0`.
  ///
  /// # Errors
  ///
  /// Returns an error if the fraction does not represent a whole percentage,
  /// is out of range, or the end threshold control cannot be updated.
  pub fn set_charge_threshold_end(
    &mut self,
    charge_threshold_end: f64,
  ) -> misstep::Result<()> {
    self.charge_threshold_end = self.set_charge_threshold(
      "end",
      self.charge_threshold_path_end(),
      charge_threshold_end,
    )?;
    Ok(())
  }

  /// Lists the available ACPI platform profiles, or an empty list if the
  /// kernel does not expose profile choices.
  ///
  /// # Errors
  ///
  /// Returns an error if the ACPI profile choices file cannot be read for a
  /// reason other than being absent.
  pub fn get_available_platform_profiles() -> misstep::Result<Vec<String>> {
    log::trace!("reading available platform profiles");

    let path = "/sys/firmware/acpi/platform_profile_choices";

    let Some(content) = fs::read(path)
      .context("failed to read available ACPI platform profiles")?
    else {
      return Ok(Vec::new());
    };

    Ok(
      content
        .split_whitespace()
        .map(ToString::to_string)
        .collect(),
    )
  }

  /// Sets the platform profile.
  /// This changes the system performance, temperature, fan, and other hardware
  /// related characteristics.
  ///
  /// Also see [`The Kernel docs`] for this.
  ///
  /// [`The Kernel docs`]: <https://docs.kernel.org/userspace-api/sysfs-platform_profile.html>
  ///
  /// # Errors
  ///
  /// Returns an error if the profile is not listed as available, the profile
  /// choices cannot be read, or the active profile cannot be updated.
  pub fn set_platform_profile(profile: &str) -> misstep::Result<()> {
    log::trace!("setting platform profile to '{profile}'");

    let profiles = Self::get_available_platform_profiles()?;

    if !profiles
      .iter()
      .any(|avail_profile| avail_profile == profile)
    {
      bail!(
        "profile '{profile}' is not available for system. valid profiles: \
         {profiles}",
        profiles = profiles.join(", "),
      );
    }

    fs::write("/sys/firmware/acpi/platform_profile", profile).context(
      "this probably means that your system does not support changing ACPI \
       profiles",
    )
  }

  /// Reads the current ACPI platform profile.
  ///
  /// # Errors
  ///
  /// Returns an error if the platform profile file is missing or unreadable.
  pub fn platform_profile() -> misstep::Result<String> {
    log::trace!("reading current platform profile");

    fs::read("/sys/firmware/acpi/platform_profile")
      .context("failed to read platform profile")?
      .context("failed to find platform profile")
  }
}

#[derive(Default, Debug, Clone, PartialEq)]
#[must_use]
pub struct Delta {
  pub charge_threshold_start: Option<fs::Setting<f64>>,
  pub charge_threshold_end:   Option<fs::Setting<f64>>,
}

fs::impl_delta!(Delta {
  charge_threshold_start,
  charge_threshold_end,
});

impl Delta {
  /// Validates both configured charge thresholds before applying either.
  ///
  /// # Errors
  ///
  /// Returns an error if a threshold does not represent a whole percentage
  /// from 0 to 100 or its control cannot be updated. The end threshold is still
  /// set if the start threshold fails.
  pub fn apply(&self, power_supply: &mut PowerSupply) -> misstep::Result<()> {
    let start = self.charge_threshold_start.as_ref();
    let end = self.charge_threshold_end.as_ref();
    for setting in [start, end].into_iter().flatten() {
      threshold_percentage(setting.value)?;
    }
    fs::combine_failures([
      start.map(|setting| {
        setting.apply(|&value| power_supply.set_charge_threshold_start(value))
      }),
      end.map(|setting| {
        setting.apply(|&value| power_supply.set_charge_threshold_end(value))
      }),
    ])
  }
}

#[cfg(test)]
mod tests {
  use std::{
    fs,
    io::ErrorKind,
    path::PathBuf,
  };

  use super::{
    Delta,
    PowerSupply,
    PowerSupplyInventory,
  };
  use crate::test_support::SystemFixture;

  #[test]
  fn charge_thresholds_write_only_valid_whole_percentages() {
    let fixture = SystemFixture::new();
    let battery = "/sys/class/power_supply/BAT0";
    fixture.write(format!("{battery}/type"), "Battery");
    let start = format!("{battery}/charge_control_start_threshold");
    let end = format!("{battery}/charge_control_end_threshold");
    fixture.write(&start, "40");
    fixture.write(&end, "80");
    let mut supply = PowerSupply::all().unwrap().pop().unwrap();
    for percent in 0..=100 {
      let value = f64::from(percent) / 100.0;
      supply.set_charge_threshold_start(value).unwrap();
      supply.set_charge_threshold_end(value).unwrap();
      assert_eq!(
        fs::read_to_string(fixture.path(&start)).unwrap(),
        percent.to_string()
      );
      assert_eq!(
        fs::read_to_string(fixture.path(&end)).unwrap(),
        percent.to_string()
      );
    }
    let writes = fixture.write_count(&start) + fixture.write_count(&end);
    for invalid in [-0.01, 1.01, 0.405, f64::NAN, f64::INFINITY] {
      assert!(supply.set_charge_threshold_start(invalid).is_err());
      assert!(supply.set_charge_threshold_end(invalid).is_err());
      assert!(
        Delta {
          charge_threshold_start: Some(0.4.into()),
          charge_threshold_end:   Some(invalid.into()),
        }
        .apply(&mut supply)
        .is_err()
      );
    }
    assert_eq!(
      fixture.write_count(&start) + fixture.write_count(&end),
      writes
    );
    assert_eq!(supply.charge_threshold_start, 1.0);
    assert_eq!(supply.charge_threshold_end, 1.0);
  }

  #[test]
  fn failed_start_threshold_does_not_skip_end() {
    let fixture = SystemFixture::new();
    let battery = "/sys/class/power_supply/BAT0";
    let start = format!("{battery}/charge_control_start_threshold");
    let end = format!("{battery}/charge_control_end_threshold");
    fixture.write(format!("{battery}/type"), "Battery");
    let delta = Delta {
      charge_threshold_start: Some(0.4.into()),
      charge_threshold_end:   Some(0.6.into()),
    };
    let apply = || {
      let mut supply = PowerSupply::all().unwrap().pop().unwrap();
      delta.apply(&mut supply).unwrap_err().to_string()
    };
    let read = |path: &str| fs::read_to_string(fixture.path(path)).unwrap();

    let error = apply();
    assert!(error.contains("charge start threshold"), "{error}");
    assert!(error.contains("charge end threshold"), "{error}");

    fixture.write(&end, "80");
    let error = apply();
    assert!(error.contains("charge start threshold"), "{error}");
    assert!(!error.contains("charge end threshold"), "{error}");
    assert_eq!(read(&end), "60");
    assert!(!fixture.path(&start).exists());

    fixture.write(&start, "30");
    fixture.write(&end, "80");
    fixture.write_result(&start, Err(ErrorKind::InvalidInput));
    let error = apply();
    assert!(error.contains("charge threshold start"), "{error}");
    assert_eq!(read(&start), "30");
    assert_eq!(read(&end), "60");
  }

  struct BatteryFixture {
    system: SystemFixture,
    path:   PathBuf,
  }

  impl BatteryFixture {
    fn new() -> Self {
      let system = SystemFixture::new();
      let fixture = Self {
        path: system.path("/sys/class/power_supply/BAT0"),
        system,
      };
      fixture.write("type", "Battery");
      fixture
    }

    fn write(&self, name: &str, value: &str) {
      self.system.write(self.path.join(name), value);
    }

    fn power_supply(&self) -> PowerSupply {
      PowerSupply {
        name:                   "BAT0".to_owned(),
        path:                   self.path.clone(),
        type_:                  String::new(),
        is_from_peripheral:     false,
        charge_state:           None,
        charge_percent:         None,
        cycles:                 None,
        health:                 None,
        charge_threshold_start: 0.0,
        charge_threshold_end:   1.0,
        drain_rate_watts:       None,
        threshold_config:       None,
      }
    }
  }

  #[test]
  fn scan_health_good_falls_back_to_energy_ratio_when_state_of_health_is_missing()
   {
    let fixture = BatteryFixture::new();
    fixture.write("health", "Good");
    fixture.write("energy_full", "75000000");
    fixture.write("energy_full_design", "100000000");

    let mut power_supply = fixture.power_supply();
    power_supply.scan().expect("scan battery fixture");

    assert_eq!(power_supply.health, Some(0.75));
  }

  #[test]
  fn scan_state_of_health_percentage_overrides_energy_ratio_with_health_good() {
    let fixture = BatteryFixture::new();
    fixture.write("health", "Good");
    fixture.write("state_of_health", "82");
    fixture.write("energy_full", "40000000");
    fixture.write("energy_full_design", "100000000");

    let mut power_supply = fixture.power_supply();
    power_supply.scan().expect("scan battery fixture");

    assert_eq!(power_supply.health, Some(0.82));
  }

  #[test]
  fn scan_health_falls_back_to_charge_ratio() {
    let fixture = BatteryFixture::new();
    fixture.write("health", "Good");
    fixture.write("charge_full", "4100000");
    fixture.write("charge_full_design", "5000000");

    let mut power_supply = fixture.power_supply();
    power_supply.scan().expect("scan battery fixture");

    assert_eq!(power_supply.health, Some(0.82));
  }

  #[test]
  fn scan_health_ignores_malformed_optional_source_and_uses_next_pair() {
    let fixture = BatteryFixture::new();
    fixture.write("state_of_health", "Good");
    fixture.write("energy_full", "invalid");
    fixture.write("energy_full_design", "100000000");
    fixture.write("charge_full", "4500000");
    fixture.write("charge_full_design", "5000000");

    let mut power_supply = fixture.power_supply();
    power_supply.scan().expect("scan battery fixture");

    assert_eq!(power_supply.health, Some(0.9));
  }

  #[test]
  fn discovery_keeps_valid_supplies_when_another_supply_is_broken() {
    let fixture = BatteryFixture::new();
    fs::remove_file(fixture.path.join("type")).expect("remove fixture type");

    let broken = fixture.path.join("broken");
    fs::create_dir(&broken).expect("create broken supply");

    let battery = fixture.path.join("BAT0");
    fs::create_dir(&battery).expect("create battery supply");
    fs::write(battery.join("type"), "Battery").expect("write battery type");
    fs::write(battery.join("energy_full"), "80000000")
      .expect("write full energy");
    fs::write(battery.join("energy_full_design"), "100000000")
      .expect("write design energy");

    let inventory = PowerSupplyInventory::scan_in(&fixture.path)
      .expect("discover power supplies");
    assert!(
      inventory
        .failures
        .iter()
        .any(|failure| failure.contains("broken"))
    );
    let power_supplies = inventory.devices;

    assert_eq!(power_supplies.len(), 1);
    assert_eq!(power_supplies[0].name, "BAT0");
    assert_eq!(power_supplies[0].health, Some(0.8));
  }
}
