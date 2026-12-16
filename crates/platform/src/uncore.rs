use std::{
  fmt,
  hash,
  path::{
    Path,
    PathBuf,
  },
};

use misstep::{
  OptionExt as _,
  ResultExt as _,
  bail,
};
use yansi::Paint as _;

use crate::fs;

const UNCORE_PATH: &str = "/sys/devices/system/cpu/intel_uncore_frequency";

#[derive(Debug, Clone)]
pub struct Uncore {
  pub name:            String,
  pub path:            PathBuf,
  pub initial_min_khz: u64,
  pub initial_max_khz: u64,
  pub min_khz:         u64,
  pub max_khz:         u64,
}

impl PartialEq for Uncore {
  fn eq(&self, other: &Self) -> bool {
    self.name == other.name
  }
}

impl Eq for Uncore {}

impl hash::Hash for Uncore {
  fn hash<H: hash::Hasher>(&self, state: &mut H) {
    self.name.hash(state);
  }
}

impl fmt::Display for Uncore {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "uncore device '{name}'", name = self.name.cyan())
  }
}

pub type UncoreInventory = fs::Inventory<Uncore>;

impl UncoreInventory {
  /// Discovers Intel uncore frequency devices and records individual failures.
  ///
  /// # Errors
  ///
  /// Returns an error if the uncore sysfs directory exists but cannot be
  /// opened. An absent directory yields an empty inventory.
  pub fn scan() -> misstep::Result<Self> {
    let Some(entries) = fs::read_dir(UNCORE_PATH)
      .context("failed to read Intel uncore frequency devices")?
    else {
      return Ok(Self {
        devices:  Vec::new(),
        failures: Vec::new(),
      });
    };
    Ok(Self::scan_entries(entries, "uncore", |entry| {
      let name = entry.file_name().to_string_lossy().into_owned();
      let path = fs::canonicalize(entry.path())?.with_context(|| {
        format!("uncore {name:?} disappeared during discovery")
      })?;
      if !path.is_dir() {
        return Ok(None);
      }
      Uncore::scan(name, path).map(Some)
    }))
  }
}

impl Uncore {
  /// Lists uncore devices, logging any partial discovery failures.
  ///
  /// # Errors
  ///
  /// Returns an error if the inventory directory cannot be opened or
  /// discovery reports failures without finding any devices.
  pub fn all() -> misstep::Result<Vec<Self>> {
    UncoreInventory::scan()?.into_devices("uncore")
  }

  fn scan(name: String, path: PathBuf) -> misstep::Result<Self> {
    let initial_min_khz = read_required(&path, "initial_min_freq_khz")?;
    let initial_max_khz = read_required(&path, "initial_max_freq_khz")?;
    let min_khz = read_required(&path, "min_freq_khz")?;
    let max_khz = read_required(&path, "max_freq_khz")?;

    Ok(Self {
      name,
      path,
      initial_min_khz,
      initial_max_khz,
      min_khz,
      max_khz,
    })
  }

  /// Sets the minimum uncore frequency in kHz.
  ///
  /// # Errors
  ///
  /// Returns an error if `value` is below the initial minimum or the sysfs
  /// control cannot be updated or read.
  pub fn set_min_khz(&self, value: u64) -> misstep::Result<()> {
    if value < self.initial_min_khz {
      bail!(
        "new uncore minimum frequency ({value} kHz) cannot be lower than the \
         initial minimum frequency ({min} kHz) for {self}",
        min = self.initial_min_khz,
      );
    }
    let observed = fs::write_observed(
      self.path.join("min_freq_khz"),
      &value.to_string(),
      "uncore minimum frequency",
    )
    .with_context(|| format!("failed to set minimum frequency for {self}"))?;

    log::trace!("{self} minimum frequency set to {observed} kHz");
    Ok(())
  }

  /// Sets the maximum uncore frequency in kHz.
  ///
  /// # Errors
  ///
  /// Returns an error if `value` is above the initial maximum or the sysfs
  /// control cannot be updated or read.
  pub fn set_max_khz(&self, value: u64) -> misstep::Result<()> {
    if value > self.initial_max_khz {
      bail!(
        "new uncore maximum frequency ({value} kHz) cannot be higher than the \
         initial maximum frequency ({max} kHz) for {self}",
        max = self.initial_max_khz,
      );
    }
    let observed = fs::write_observed(
      self.path.join("max_freq_khz"),
      &value.to_string(),
      "uncore maximum frequency",
    )
    .with_context(|| format!("failed to set maximum frequency for {self}"))?;

    log::trace!("{self} maximum frequency set to {observed} kHz");
    Ok(())
  }
}

fn read_required(path: &Path, file: &str) -> misstep::Result<u64> {
  fs::read_n::<u64>(path.join(file))?.with_context(|| {
    format!(
      "missing uncore frequency file '{}'",
      path.join(file).display()
    )
  })
}

#[derive(Default, Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct Delta {
  pub frequency_khz_minimum: Option<fs::Setting<u64>>,
  pub frequency_khz_maximum: Option<fs::Setting<u64>>,
}

fs::impl_delta!(Delta {
  frequency_khz_minimum,
  frequency_khz_maximum,
});

impl Delta {
  /// Applies the configured minimum and maximum uncore frequencies.
  ///
  /// # Errors
  ///
  /// Returns an error if the resulting minimum exceeds the maximum, a bound
  /// exceeds the initial hardware limits, or a control cannot be updated.
  /// One bound may already have been written when an error occurs.
  pub fn apply(&self, uncore: &Uncore) -> misstep::Result<()> {
    let minimum = self.frequency_khz_minimum.as_ref();
    let maximum = self.frequency_khz_maximum.as_ref();
    let target_min = minimum.map_or(uncore.min_khz, |setting| setting.value);
    let target_max = maximum.map_or(uncore.max_khz, |setting| setting.value);

    if target_min > target_max {
      bail!(
        "new uncore minimum frequency ({target_min} kHz) cannot be higher \
         than the new maximum frequency ({target_max} kHz) for {uncore}"
      );
    }

    let apply_min = || {
      minimum.map_or(Ok(()), |setting| {
        setting.apply(|&value| uncore.set_min_khz(value))
      })
    };
    let apply_max = || {
      maximum.map_or(Ok(()), |setting| {
        setting.apply(|&value| uncore.set_max_khz(value))
      })
    };
    if target_min > uncore.max_khz {
      apply_max()?;
      apply_min()?;
    } else {
      apply_min()?;
      apply_max()?;
    }

    Ok(())
  }
}
