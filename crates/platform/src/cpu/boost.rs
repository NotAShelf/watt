use std::{
  collections::BTreeSet,
  path::PathBuf,
};

use misstep::{
  OptionExt as _,
  bail,
};

use super::Cpu;
use crate::fs;

const GLOBAL_CONTROLS: [(&str, bool); 4] = [
  ("/sys/devices/system/cpu/intel_pstate/no_turbo", true),
  ("/sys/devices/system/cpu/amd_pstate/cpufreq/boost", false),
  (
    "/sys/devices/system/cpu/cpufreq/amd_pstate_enable_boost",
    false,
  ),
  ("/sys/devices/system/cpu/cpufreq/boost", false),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoostCapabilities {
  pub paths:    Vec<PathBuf>,
  pub global:   bool,
  pub inverted: bool,
}

impl Cpu {
  pub fn boost_capabilities<'a>(
    cpus: impl Iterator<Item = &'a Self>,
  ) -> Option<BoostCapabilities> {
    BoostCapabilities::discover(cpus)
  }
}

impl BoostCapabilities {
  pub(super) fn discover<'a>(
    cpus: impl Iterator<Item = &'a Cpu>,
  ) -> Option<Self> {
    if let Some((path, inverted)) =
      GLOBAL_CONTROLS.iter().find(|(path, _)| fs::exists(path))
    {
      return Some(Self {
        paths:    vec![PathBuf::from(path)],
        inverted: *inverted,
        global:   true,
      });
    }
    let paths: BTreeSet<_> = cpus
      .map(|cpu| cpu.cpufreq_path("boost"))
      .filter(|path| fs::exists(path))
      .collect();
    (!paths.is_empty()).then(|| {
      Self {
        paths:    paths.into_iter().collect(),
        inverted: false,
        global:   false,
      }
    })
  }

  /// Reports whether boost is enabled on every selected control.
  ///
  /// # Errors
  ///
  /// Returns an error if a control is missing, cannot be read, or contains a
  /// value other than `0` or `1`.
  pub fn read(&self) -> misstep::Result<bool> {
    let mut enabled = true;
    for path in &self.paths {
      let value = fs::read_n::<u8>(path)?.with_context(|| {
        format!("boost control disappeared: {}", path.display())
      })?;
      if value > 1 {
        bail!("invalid boost value {value} at {}", path.display());
      }
      enabled &= (value == 1) != self.inverted;
    }
    Ok(enabled)
  }

  pub(super) fn write(&self, enabled: bool) -> misstep::Result<()> {
    let value = if enabled == self.inverted { "0" } else { "1" };
    let failures: Vec<_> = self
      .paths
      .iter()
      .filter_map(|path| {
        fs::write_verified(path, value, "CPU boost")
          .err()
          .map(|error| format!("{}: {error}", path.display()))
      })
      .collect();
    if !failures.is_empty() {
      bail!("CPU boost application failed: {}", failures.join("; "));
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use std::{
    fs as stdfs,
    io::ErrorKind,
    iter,
  };

  use super::*;
  use crate::test_support::SystemFixture;

  const NO_TURBO: &str = "/sys/devices/system/cpu/intel_pstate/no_turbo";

  #[test]
  fn global_backends_share_read_write_semantics() {
    for (path, disabled, enabled) in [
      (NO_TURBO, "1", "0"),
      ("/sys/devices/system/cpu/amd_pstate/cpufreq/boost", "0", "1"),
      (
        "/sys/devices/system/cpu/cpufreq/amd_pstate_enable_boost",
        "0",
        "1",
      ),
      ("/sys/devices/system/cpu/cpufreq/boost", "0", "1"),
    ] {
      let fixture = SystemFixture::new();
      fixture.write(path, disabled);

      let capability = Cpu::boost_capabilities(iter::empty()).unwrap();
      assert!(capability.global);
      assert_eq!(capability.inverted, enabled == "0");
      assert_eq!(capability.paths, vec![PathBuf::from(path)]);

      assert_eq!(Cpu::turbo(iter::empty()).unwrap(), Some(false));
      Cpu::set_turbo(true, iter::empty()).unwrap();
      assert_eq!(stdfs::read_to_string(fixture.path(path)).unwrap(), enabled);
      assert_eq!(Cpu::turbo(iter::empty()).unwrap(), Some(true));

      fixture.write(path, "2");
      assert!(Cpu::turbo(iter::empty()).is_err());
    }
  }

  #[test]
  fn unreadable_boost_is_an_error_rather_than_disabled_or_unsupported() {
    let fixture = SystemFixture::new();
    assert_eq!(Cpu::turbo(iter::empty()).unwrap(), None);

    fixture.write(NO_TURBO, "1");
    fixture.fail_read(NO_TURBO, ErrorKind::PermissionDenied);
    assert!(Cpu::turbo(iter::empty()).is_err());

    fixture.clear_io(NO_TURBO);
    assert_eq!(Cpu::turbo(iter::empty()).unwrap(), Some(false));
  }

  #[test]
  fn policy_boost_attempts_each_target_and_reports_partial_failure() {
    let fixture = SystemFixture::new();
    let shared_boost =
      fixture.policy(0, &[0, 1], "amd-pstate-epp").join("boost");
    let other_boost = fixture.policy(2, &[2], "amd-pstate-epp").join("boost");
    fixture.cpu_telemetry(&[0, 1, 2]);
    for path in [&shared_boost, &other_boost] {
      fixture.write(path, "0");
    }

    let cpus = Cpu::all().unwrap();
    let capability = Cpu::boost_capabilities(cpus.iter()).unwrap();
    assert!(!capability.global);
    assert!(!capability.inverted);
    assert_eq!(capability.paths, vec![
      shared_boost.clone(),
      other_boost.clone()
    ]);

    fixture.write_result(&shared_boost, Err(ErrorKind::PermissionDenied));
    assert!(Cpu::set_turbo(true, cpus.iter()).is_err());
    assert_eq!(fixture.write_count(&shared_boost), 1);
    assert_eq!(fixture.write_count(&other_boost), 1);
    assert_eq!(stdfs::read_to_string(&other_boost).unwrap(), "1");
    assert_eq!(Cpu::turbo(cpus.iter()).unwrap(), Some(false));

    fixture.clear_io(&shared_boost);
    Cpu::set_turbo(true, cpus.iter()).unwrap();
    assert_eq!(Cpu::turbo(cpus.iter()).unwrap(), Some(true));
  }

  #[test]
  fn policy_boost_reports_failure_when_every_target_fails() {
    let fixture = SystemFixture::new();
    let boost_paths = [
      fixture.policy(0, &[0], "amd-pstate-epp").join("boost"),
      fixture.policy(1, &[1], "amd-pstate-epp").join("boost"),
    ];
    fixture.cpu_telemetry(&[0, 1]);
    for path in &boost_paths {
      fixture.write(path, "0");
      fixture.write_result(path, Err(ErrorKind::PermissionDenied));
    }

    let cpus = Cpu::all().unwrap();
    let message = format!("{}", Cpu::set_turbo(true, cpus.iter()).unwrap_err());
    for path in &boost_paths {
      assert!(message.contains(&path.display().to_string()));
    }
    assert_eq!(Cpu::turbo(cpus.iter()).unwrap(), Some(false));
  }
}
