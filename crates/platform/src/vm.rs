use std::{
  num::NonZeroU64,
  path::PathBuf,
};

use misstep::{
  OptionExt as _,
  ResultExt as _,
  bail,
};

use crate::fs;

#[derive(Default, Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct Delta {
  pub dirty_bytes:                 Option<fs::Setting<u64>>,
  pub dirty_ratio:                 Option<fs::Setting<u8>>,
  pub dirty_background_bytes:      Option<fs::Setting<u64>>,
  pub dirty_background_ratio:      Option<fs::Setting<u8>>,
  pub transparent_hugepages:       Option<fs::Setting<String>>,
  pub transparent_hugepage_defrag: Option<fs::Setting<String>>,
}

fs::impl_delta!(Delta {
  dirty_bytes,
  dirty_ratio,
  dirty_background_bytes,
  dirty_background_ratio,
  transparent_hugepages,
  transparent_hugepage_defrag,
});

impl Delta {
  /// Checks the configured dirty-page limits and transparent hugepage modes.
  ///
  /// # Errors
  ///
  /// Returns an error if either dirty-page limit is specified as both bytes
  /// and a ratio, or a transparent hugepage mode is unrecognized.
  pub fn validate(&self) -> misstep::Result<()> {
    if self.dirty_bytes.is_some() && self.dirty_ratio.is_some() {
      bail!("`vm.dirty-bytes` conflicts with `vm.dirty-ratio`");
    }
    if self.dirty_background_bytes.is_some()
      && self.dirty_background_ratio.is_some()
    {
      bail!(
        "`vm.dirty-background-bytes` conflicts with \
         `vm.dirty-background-ratio`"
      );
    }

    if let Some(setting) = &self.transparent_hugepages {
      validate_hugepage_mode(&setting.value)?;
    }

    if let Some(setting) = &self.transparent_hugepage_defrag {
      validate_hugepage_defrag(&setting.value)?;
    }

    Ok(())
  }

  /// Validates and applies the configured virtual memory settings.
  ///
  /// # Errors
  ///
  /// Returns an error if [`Self::validate`] fails or a required sysctl or
  /// transparent hugepage control cannot be updated. A write failure does
  /// not roll back earlier settings.
  pub fn apply(&self) -> misstep::Result<()> {
    self.validate()?;

    for (limit, bytes, ratio) in [
      (DirtyLimit::Foreground, &self.dirty_bytes, &self.dirty_ratio),
      (
        DirtyLimit::Background,
        &self.dirty_background_bytes,
        &self.dirty_background_ratio,
      ),
    ] {
      if let Some(setting) = bytes {
        setting.apply(|&value| {
          let value = NonZeroU64::new(value)
            .context("VM dirty byte limit must be greater than zero")?;
          fs::write_dirty_limit(limit, DirtyValue::Bytes(value))
        })?;
      } else if let Some(setting) = ratio {
        setting.apply(|&value| {
          fs::write_dirty_limit(limit, DirtyValue::Ratio(value))
        })?;
      }
    }

    if let Some(setting) = &self.transparent_hugepages {
      setting.apply(|value| write_transparent_hugepage("enabled", value))?;
    }
    if let Some(setting) = &self.transparent_hugepage_defrag {
      setting.apply(|value| write_transparent_hugepage("defrag", value))?;
    }

    Ok(())
  }
}

/// Checks the requested transparent hugepage mode.
///
/// # Errors
///
/// Returns an error unless `value` is `always`, `madvise`, or `never`.
pub fn validate_hugepage_mode(value: &str) -> misstep::Result<()> {
  if !matches!(value, "always" | "madvise" | "never") {
    bail!("invalid `vm.transparent-hugepages`: {value}");
  }
  Ok(())
}

/// Checks the requested transparent hugepage defragmentation mode.
///
/// # Errors
///
/// Returns an error unless `value` is `always`, `defer`, `defer+madvise`,
/// `madvise`, or `never`.
pub fn validate_hugepage_defrag(value: &str) -> misstep::Result<()> {
  if !matches!(
    value,
    "always" | "defer" | "defer+madvise" | "madvise" | "never"
  ) {
    bail!("invalid `vm.transparent-hugepage-defrag`: {value}");
  }
  Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum DirtyLimit {
  Foreground,
  Background,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirtyValue {
  Bytes(NonZeroU64),
  Ratio(u8),
}

impl DirtyValue {
  pub(crate) fn number(self) -> u64 {
    match self {
      Self::Bytes(bytes) => bytes.get(),
      Self::Ratio(ratio) => u64::from(ratio),
    }
  }
}

impl DirtyLimit {
  const fn paths(self) -> (&'static str, &'static str) {
    match self {
      Self::Foreground => {
        ("/proc/sys/vm/dirty_bytes", "/proc/sys/vm/dirty_ratio")
      },
      Self::Background => {
        (
          "/proc/sys/vm/dirty_background_bytes",
          "/proc/sys/vm/dirty_background_ratio",
        )
      },
    }
  }

  pub(crate) const fn control(self, value: DirtyValue) -> &'static str {
    let (bytes, ratio) = self.paths();
    match value {
      DirtyValue::Bytes(_) => bytes,
      DirtyValue::Ratio(_) => ratio,
    }
  }

  pub(crate) fn read(self) -> misstep::Result<DirtyValue> {
    let (bytes_path, ratio_path) = self.paths();
    let bytes = fs::read_n(bytes_path)?
      .with_context(|| format!("missing VM sysctl '{bytes_path}'"))?;
    let ratio = fs::read_n(ratio_path)?
      .with_context(|| format!("missing VM sysctl '{ratio_path}'"))?;
    match (NonZeroU64::new(bytes), ratio) {
      (Some(bytes), 0) => Ok(DirtyValue::Bytes(bytes)),
      (None, ratio) => Ok(DirtyValue::Ratio(ratio)),
      (Some(_), _) => {
        bail!("both '{bytes_path}' and '{ratio_path}' are nonzero")
      },
    }
  }

  pub(crate) fn set(
    self,
    target: DirtyValue,
    owned: &mut DirtyValue,
  ) -> misstep::Result<()> {
    if target == *owned {
      return Ok(());
    }

    if self == Self::Foreground
      && matches!(
        (*owned, target),
        (DirtyValue::Bytes(_), DirtyValue::Ratio(0))
      )
    {
      // The foreground handler only clears bytes when the ratio changes.
      self.write_step(DirtyValue::Ratio(1), owned)?;
    }
    self.write_step(target, owned)
  }

  fn write_step(
    self,
    target: DirtyValue,
    owned: &mut DirtyValue,
  ) -> misstep::Result<()> {
    let control = self.control(target);
    fs::write_untracked(&fs::path(control), &target.number().to_string())?;
    let previous = *owned;
    *owned = target;

    let observed = self.read()?;
    if observed != target {
      if observed == previous {
        *owned = previous;
      }
      bail!("VM sysctl '{control}' did not retain {}", target.number());
    }

    Ok(())
  }
}

fn write_transparent_hugepage(name: &str, value: &str) -> misstep::Result<()> {
  let base = transparent_hugepage_path()
    .context("transparent hugepage control is not available")?;
  fs::write(base.join(name), value)
    .with_context(|| format!("failed to set transparent hugepage '{name}'"))
}

fn transparent_hugepage_path() -> Option<PathBuf> {
  let path = fs::path("/sys/kernel/mm/transparent_hugepage");
  if fs::exists(&path) {
    return Some(path);
  }

  let path = fs::path("/sys/kernel/mm/redhat_transparent_hugepage");

  fs::exists(&path).then_some(path)
}

#[cfg(test)]
mod tests {
  use std::io::ErrorKind;

  use super::*;
  use crate::test_support::SystemFixture;

  fn emulate_dirty_limit(
    fixture: &SystemFixture,
    limit: DirtyLimit,
    bytes: &str,
    ratio: &str,
  ) {
    let (bytes_path, ratio_path) = limit.paths();
    fixture.write(bytes_path, bytes);
    fixture.write(ratio_path, ratio);
    let always_reset_peer = limit == DirtyLimit::Background;
    fixture.reset_peer_on_write(bytes_path, ratio_path, always_reset_peer);
    fixture.reset_peer_on_write(ratio_path, bytes_path, always_reset_peer);
  }

  #[test]
  fn dirty_limits_keep_original_units() {
    let fixture = SystemFixture::new();
    emulate_dirty_limit(&fixture, DirtyLimit::Foreground, "0", "20");
    emulate_dirty_limit(&fixture, DirtyLimit::Background, "65536", "0");
    let _managed = fs::manage_settings();
    fs::begin_settings_iteration();
    Delta {
      dirty_bytes: Some(131_072.into()),
      dirty_background_ratio: Some(5.into()),
      ..Delta::default()
    }
    .apply()
    .unwrap();

    fs::begin_settings_iteration();
    Delta {
      dirty_ratio: Some(25.into()),
      dirty_background_bytes: Some(262_144.into()),
      ..Delta::default()
    }
    .apply()
    .unwrap();
    assert!(fs::restore_unmanaged_settings().is_empty());
    assert_eq!(
      DirtyLimit::Foreground.read().unwrap(),
      DirtyValue::Ratio(25)
    );
    assert_eq!(DirtyLimit::Background.read().unwrap().number(), 262_144);
    let applied = fs::applied_settings();
    assert_eq!(applied.len(), 2);
    for path in [
      "/proc/sys/vm/dirty_ratio",
      "/proc/sys/vm/dirty_background_bytes",
    ] {
      assert!(applied.iter().any(|entry| {
        entry.path == fixture.path(path) && entry.is_verified()
      }));
    }

    fs::begin_settings_iteration();
    assert!(fs::restore_unmanaged_settings().is_empty());
    assert_eq!(
      DirtyLimit::Foreground.read().unwrap(),
      DirtyValue::Ratio(20)
    );
    assert_eq!(DirtyLimit::Background.read().unwrap().number(), 65_536);
  }

  #[test]
  fn dirty_limits_keep_external_edits() {
    let fixture = SystemFixture::new();
    let limit = DirtyLimit::Foreground;
    emulate_dirty_limit(&fixture, limit, "0", "20");
    let _managed = fs::manage_settings();
    fs::begin_settings_iteration();
    fs::write_dirty_limit(limit, DirtyValue::Ratio(0)).unwrap();
    fixture.write("/proc/sys/vm/dirty_bytes", "65536");

    fs::begin_settings_iteration();
    assert!(fs::restore_unmanaged_settings().is_empty());
    assert_eq!(limit.read().unwrap().number(), 65_536);
    assert_eq!(fs::applied_settings(), []);
  }

  #[test]
  fn zero_ratio_restore_retries() {
    let fixture = SystemFixture::new();
    let limit = DirtyLimit::Foreground;
    emulate_dirty_limit(&fixture, limit, "0", "0");
    let _managed = fs::manage_settings();
    fs::begin_settings_iteration();
    Delta {
      dirty_bytes: Some(131_072.into()),
      ..Delta::default()
    }
    .apply()
    .unwrap();
    fixture.fail_read_after_write(
      "/proc/sys/vm/dirty_ratio",
      ErrorKind::PermissionDenied,
    );

    fs::begin_settings_iteration();
    assert_eq!(fs::restore_unmanaged_settings().len(), 1);
    assert_eq!(limit.read().unwrap(), DirtyValue::Ratio(1));
    assert!(fs::restore_unmanaged_settings().is_empty());
    assert_eq!(limit.read().unwrap(), DirtyValue::Ratio(0));
    assert_eq!(fs::applied_settings(), []);
  }
}
