use std::{
  fmt,
  fs::DirEntry,
  hash,
  iter,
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

#[derive(Debug, Clone)]
pub struct Gpu {
  pub name:    String,
  pub path:    PathBuf,
  panel_paths: Vec<PathBuf>,
  radeon_path: Option<PathBuf>,
}

impl PartialEq for Gpu {
  fn eq(&self, other: &Self) -> bool {
    self.name == other.name
  }
}

impl Eq for Gpu {}

impl hash::Hash for Gpu {
  fn hash<H: hash::Hasher>(&self, state: &mut H) {
    self.name.hash(state);
  }
}

impl fmt::Display for Gpu {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "GPU '{name}'", name = self.name.cyan())
  }
}

pub type GpuInventory = fs::Inventory<Gpu>;

impl GpuInventory {
  /// Discovers DRM cards and records individual scan failures.
  ///
  /// # Errors
  ///
  /// Returns an error if `/sys/class/drm` is missing or cannot be opened.
  pub fn scan() -> misstep::Result<Self> {
    let entries = fs::read_dir("/sys/class/drm")?
      .context("DRM inventory directory is unavailable")?;
    Ok(Self::scan_entries(entries, "GPU", Gpu::scan))
  }
}

impl Gpu {
  /// Lists DRM cards, logging any partial discovery failures.
  ///
  /// # Errors
  ///
  /// Returns an error if the inventory directory is unavailable or discovery
  /// reports failures without finding any cards.
  pub fn all() -> misstep::Result<Vec<Self>> {
    GpuInventory::scan()?.into_devices("GPU")
  }

  fn scan(entry: &DirEntry) -> misstep::Result<Option<Self>> {
    let name = entry.file_name().to_string_lossy().into_owned();
    if !name.strip_prefix("card").is_some_and(|index| {
      !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit())
    }) {
      return Ok(None);
    }
    let path = fs::canonicalize(entry.path())?
      .with_context(|| format!("GPU {name:?} disappeared during discovery"))?;
    let panel_paths = Self::scan_panel_power_savings(&path)?;
    let radeon_path = fs::canonicalize(path.join("device"))?
      .filter(|device| device.join("power_method").exists());
    Ok(Some(Self {
      name,
      path,
      panel_paths,
      radeon_path,
    }))
  }

  /// amdgpu registers `panel_power_savings` on eDP connector devices, which
  /// sysfs nests under the card as `cardN-eDP-M/amdgpu/`.
  fn scan_panel_power_savings(card: &Path) -> misstep::Result<Vec<PathBuf>> {
    const CONTROL: &str = "amdgpu/panel_power_savings";

    let Some(entries) = fs::read_dir(card)? else {
      return Ok(Vec::new());
    };
    // Connector directories are named after the card's own sysfs directory,
    // not the `/sys/class/drm` entry the card was found through.
    let prefix = format!(
      "{}-",
      card.file_name().unwrap_or_default().to_string_lossy()
    );
    let mut connectors = Vec::new();
    for entry in entries {
      let entry = entry.with_context(|| {
        format!("failed to read connector entry of '{}'", card.display())
      })?;
      if entry.file_name().to_string_lossy().starts_with(&prefix) {
        let control = entry.path().join(CONTROL);
        if control.exists() {
          connectors.push(control);
        }
      }
    }
    connectors.sort();
    Ok(connectors)
  }

  pub fn control_roots(&self) -> impl Iterator<Item = &Path> {
    iter::once(self.path.as_path()).chain(self.radeon_path.as_deref())
  }

  #[must_use]
  pub fn radeon_control_root(&self) -> Option<&Path> {
    self.radeon_path.as_deref()
  }

  /// Panel power savings controls, one per eDP panel driven by this card.
  #[must_use]
  pub fn panel_power_savings_paths(&self) -> &[PathBuf] {
    &self.panel_paths
  }

  /// Sets panel power savings on the card's supported eDP panels.
  ///
  /// # Errors
  ///
  /// Returns an error if `value` exceeds `4`, or if any panel control cannot
  /// be accessed or does not retain the requested value. Other panels may
  /// still have been updated.
  pub fn set_panel_power_savings(&self, value: u8) -> misstep::Result<()> {
    if value > 4 {
      bail!("GPU panel power savings must be between 0 and 4, got {value}");
    }

    if self.panel_paths.is_empty() {
      log::debug!("{self} does not support AMDGPU panel power savings");
      return Ok(());
    }

    let value = value.to_string();

    // The kernel rejects the write while a compositor controls the panel's
    // adaptive backlight, which must not keep the other panels from being set.
    let failures: Vec<_> = self
      .panel_paths
      .iter()
      .filter_map(|path| {
        fs::write_verified(path, &value, "panel power savings")
          .err()
          .map(|error| error.to_string())
      })
      .collect();
    if !failures.is_empty() {
      bail!(
        "failed to set panel power savings for {self}: {}",
        failures.join("; ")
      );
    }
    Ok(())
  }

  /// Sets the Radeon power mode on cards that expose the control.
  ///
  /// # Errors
  ///
  /// On a supported card, returns an error if the value is not a recognized
  /// mode or a required sysfs control cannot be updated.
  pub fn set_radeon_powersave(&self, value: &str) -> misstep::Result<()> {
    let Some(path) = &self.radeon_path else {
      log::debug!("{self} does not support Radeon power profiles");
      return Ok(());
    };
    let method = path.join("power_method");

    match value {
      "default" | "auto" | "low" | "mid" | "high" => {
        fs::write(&method, "profile")
          .with_context(|| format!("failed to set power method for {self}"))?;
        fs::write(path.join("power_profile"), value)
          .with_context(|| format!("failed to set power profile for {self}"))?;
      },
      "dynpm" => {
        fs::write(&method, "dynpm")
          .with_context(|| format!("failed to set power method for {self}"))?;
      },
      "dpm-battery" | "dpm-balanced" | "dpm-performance" => {
        fs::write(&method, "dpm")
          .with_context(|| format!("failed to set power method for {self}"))?;
        fs::write(
          path.join("power_dpm_state"),
          value.trim_start_matches("dpm-"),
        )
        .with_context(|| format!("failed to set DPM state for {self}"))?;
      },
      _ => bail!("invalid Radeon powersave value: {value}"),
    }

    Ok(())
  }
}

#[derive(Default, Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct Delta {
  pub panel_power_savings: Option<fs::Setting<u8>>,
  pub radeon_powersave:    Option<fs::Setting<String>>,
}

fs::impl_delta!(Delta {
  panel_power_savings,
  radeon_powersave,
});

impl Delta {
  /// Applies the configured power settings to this GPU.
  ///
  /// # Errors
  ///
  /// Propagates errors from [`Gpu::set_panel_power_savings`] or
  /// [`Gpu::set_radeon_powersave`]. Earlier writes are not rolled back.
  pub fn apply(&self, gpu: &Gpu) -> misstep::Result<()> {
    if let Some(setting) = &self.panel_power_savings {
      setting.apply(|&value| gpu.set_panel_power_savings(value))?;
    }
    if let Some(setting) = &self.radeon_powersave {
      setting.apply(|value| gpu.set_radeon_powersave(value))?;
    }

    Ok(())
  }
}
