use std::{
  fs,
  io::{
    self,
    ErrorKind,
  },
  os::unix::fs::symlink,
};

use watt_platform::test_support::SystemFixture;

use super::{
  super::{
    Severity,
    tests::rule_config,
  },
  *,
};

type Verify = fn(&DaemonConfig) -> misstep::Result<Vec<Diagnostic>>;

const DEVICE_VERIFIERS: [(&str, &str, Verify); 4] = [
  ("disk", "/sys/block", DaemonConfig::verify_disk_hardware),
  (
    "usb",
    "/sys/bus/usb/devices",
    DaemonConfig::verify_usb_hardware,
  ),
  ("gpu", "/sys/class/drm", DaemonConfig::verify_gpu_hardware),
  (
    "uncore",
    "/sys/devices/system/cpu/intel_uncore_frequency",
    DaemonConfig::verify_uncore_hardware,
  ),
];

fn hardware_fixture() -> SystemFixture {
  let fixture = SystemFixture::new();
  fixture.policy(0, &[0], "intel_pstate");
  fixture.cpu_telemetry(&[0]);
  fs::create_dir_all(fixture.path("/sys/class/power_supply")).unwrap();
  for (_, root, _) in DEVICE_VERIFIERS {
    fs::create_dir_all(fixture.path(root)).unwrap();
  }
  fixture
}

fn uncore(fixture: &SystemFixture, name: &str) {
  for (file, value) in [
    ("initial_min_freq_khz", "800"),
    ("initial_max_freq_khz", "3000"),
    ("min_freq_khz", "800"),
    ("max_freq_khz", "3000"),
  ] {
    fixture.write(
      format!("/sys/devices/system/cpu/intel_uncore_frequency/{name}/{file}"),
      value,
    );
  }
}

#[test]
fn charge_thresholds_defer_dynamic_selectors_and_values() {
  let fixture = SystemFixture::new();
  fixture.write("/sys/class/power_supply/BAT0/type", "Battery");
  fixture.write("/sys/class/power_supply/BAT1/type", "Battery");
  fixture.write(
    "/sys/class/power_supply/BAT1/charge_control_start_threshold",
    "40",
  );
  fixture.write(
    "/sys/class/power_supply/BAT1/charge_control_end_threshold",
    "80",
  );
  let inventory = PowerSupplyInventory::scan().unwrap();
  assert_eq!(inventory.failures, Vec::<String>::new());
  let config: DaemonConfig = toml::from_str(
    r#"
[[rule]]
name = "unavailable"
priority = 1
power.for = ["BAT0", "missing", "BAT0"]
power.charge-threshold-end = 60
[[rule]]
name = "supported"
priority = 2
power.for = ["BAT1"]
power.charge-threshold-start = 40
power.charge-threshold-end = 80
[[rule]]
name = "dynamic-selector"
priority = 3
power.for = ["BAT0", "$power-profile-preference"]
power.charge-threshold-end = 60
[[rule]]
name = "dynamic-value"
priority = 4
power.for = ["BAT0"]
power.charge-threshold-end = "$cpu-temperature"
[[rule]]
name = "disabled"
priority = 5
if = false
power.for = ["BAT0"]
power.charge-threshold-end = 60
"#,
  )
  .unwrap();
  let diagnostics = config.verify_power_hardware(&inventory.devices);
  assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
  assert_eq!(diagnostics[0].rule, "unavailable");
  assert_eq!(diagnostics[0].field, "power.charge-threshold-end");
  assert!(diagnostics[0].message.contains("BAT0"));
  assert!(diagnostics[0].message.contains("unavailable"));
  assert_eq!(diagnostics[1].field, "power.for");
  assert!(diagnostics[1].message.contains("missing"));
  assert!(diagnostics[1].message.contains("unknown"));
}

#[test]
fn platform_fallbacks_warn_if_static_selection_fails() {
  let fixture = SystemFixture::new();
  let control = "/sys/firmware/acpi/platform_profile";
  let choices = "/sys/firmware/acpi/platform_profile_choices";
  fixture.write(control, "balanced");
  fixture.write(choices, "balanced performance");
  for (values, expected) in [
    ("['missing', 'performance']", None),
    ("['missing']", Some("none of the ordered alternatives")),
    ("[]", None),
    ("['missing', '$power-profile-preference']", None),
  ] {
    let config: DaemonConfig = toml::from_str(&format!(
      "[[rule]]\nname='platform'\npriority=1\npower.\
       platform-profile={{first-available-platform-profile={values}}}",
    ))
    .unwrap();
    let diagnostics = config.verify_platform_hardware();
    match expected {
      Some(message) => {
        assert_eq!(diagnostics.len(), 1);
        assert!(diagnostics[0].message.contains(message));
      },
      None => assert!(diagnostics.is_empty(), "{diagnostics:?}"),
    }
  }
  let config: DaemonConfig = toml::from_str(
    "[[rule]]\nname='platform'\npriority=1\npower.\
     platform-profile={first-available-platform-profile=['performance']}",
  )
  .unwrap();
  for path in [control, choices] {
    fixture.fail_read(path, ErrorKind::PermissionDenied);
    let diagnostics = config.verify_platform_hardware();
    assert_eq!(diagnostics.len(), 1);
    assert!(diagnostics[0].message.contains("unknown"));
    fixture.clear_io(path);
  }
  fs::remove_file(fixture.path(control)).unwrap();
  let diagnostics = config.verify_platform_hardware();
  assert_eq!(diagnostics.len(), 1);
  assert!(diagnostics[0].message.contains("unavailable"));
}

#[test]
fn platform_verification_distinguishes_unavailable_unknown_and_unsupported() {
  let fixture = SystemFixture::new();
  let control = "/sys/firmware/acpi/platform_profile";
  let choices = "/sys/firmware/acpi/platform_profile_choices";
  let config: DaemonConfig = toml::from_str(
    "[[rule]]\nname='platform'\npriority=1\npower.platform-profile='\
     performance'\n[[rule]]\nname='disabled'\npriority=2\nif=false\npower.\
     platform-profile='invalid'\n",
  )
  .unwrap();
  let diagnostics = config.verify_platform_hardware();
  assert_eq!(diagnostics.len(), 1);
  assert_eq!(diagnostics[0].rule, "platform");
  assert_eq!(diagnostics[0].field, "power.platform-profile");
  assert_eq!(diagnostics[0].severity, Severity::Warning);
  assert!(diagnostics[0].message.contains("unavailable"));
  let assert_warning = |expected: &str| {
    let diagnostics = config.verify_platform_hardware();
    assert_eq!(diagnostics.len(), 1);
    assert!(diagnostics[0].message.contains(expected));
  };
  fixture.write(control, "balanced");
  for (advertised, expected) in [("balanced", "unsupported"), ("", "unknown")] {
    fixture.write(choices, advertised);
    assert_warning(expected);
  }
  fixture.write(choices, "balanced performance");
  assert_eq!(config.verify_platform_hardware(), []);
  for path in [control, choices] {
    fixture.fail_read(path, ErrorKind::PermissionDenied);
    assert_warning("unknown");
    fixture.clear_io(path);
  }
  assert_eq!(config.verify_platform_hardware(), []);
  assert_eq!(
    fs::read_to_string(fixture.path(control)).unwrap(),
    "balanced"
  );
  assert_eq!(fixture.write_count(control), 0);
  assert_eq!(fixture.write_count(choices), 0);
}

#[test]
fn fallbacks_use_per_cpu_advertised_values() {
  let fixture = SystemFixture::new();
  let first = fixture.policy(0, &[0], "intel_pstate");
  let second = fixture.policy(1, &[1], "acpi-cpufreq");
  fixture.cpu_telemetry(&[0, 1]);
  fixture.write(second.join("scaling_available_governors"), "powersave");
  fixture.write("/sys/devices/system/cpu/cpu0/power/energy_perf_bias", "6");
  let config: DaemonConfig = toml::from_str(
    r#"
[[rule]]
name = "fallbacks"
priority = 1
cpu.for = [0]
cpu.governor = { first-available-governor = ["missing", "performance"] }
cpu.energy-performance-preference = { first-available-energy-performance-preference = ["missing", "power"] }
cpu.energy-perf-bias = { first-available-energy-perf-bias = ["missing", "balance-power"] }
[[rule]]
name = "numeric-is-not-advertised"
priority = 2
cpu.for = [0]
cpu.energy-performance-preference = { first-available-energy-performance-preference = ["123"] }
[[rule]]
name = "empty"
priority = 3
cpu.for = [0]
cpu.governor = { first-available-governor = [] }
[[rule]]
name = "heterogeneous"
priority = 4
cpu.governor = { first-available-governor = ["performance"] }
[[rule]]
name = "unavailable"
priority = 5
cpu.for = [1]
cpu.energy-performance-preference = { first-available-energy-performance-preference = ["power"] }
[[rule]]
name = "dynamic"
priority = 6
cpu.governor.first-available-governor = [
{ if = "?discharging", then = "performance", else = "powersave" },
]
"#,
  )
  .unwrap();
  let inventory = CpuInventory::scan().unwrap();
  let diagnostics = config.verify_cpu_hardware(&inventory.devices);
  assert_eq!(diagnostics.len(), 3);
  assert_eq!(diagnostics[0].rule, "numeric-is-not-advertised");
  assert!(
    diagnostics[0]
      .message
      .contains("none of the ordered alternatives")
  );
  assert_eq!(diagnostics[1].rule, "heterogeneous");
  assert!(diagnostics[1].message.starts_with("CPU 1:"));
  assert_eq!(diagnostics[2].rule, "unavailable");
  assert!(diagnostics[2].message.contains("control is unavailable"));
  assert_eq!(fixture.write_count(first.join("scaling_governor")), 0);
  assert_eq!(fixture.write_count(second.join("scaling_governor")), 0);

  fs::remove_file(second.join("scaling_available_governors")).unwrap();
  let inventory = CpuInventory::scan().unwrap();
  let diagnostics = config.verify_cpu_hardware(&inventory.devices);
  assert!(
    diagnostics[1]
      .message
      .contains("supported values are unknown")
  );
}

#[test]
fn partial_policy_warnings_preserve_scope_across_hotplug() {
  let fixture = SystemFixture::new();
  fixture.policy(0, &[0, 1, 2], "acpi-cpufreq");
  fixture.cpu_telemetry(&[0, 1, 2]);
  fixture.write("/sys/devices/system/cpu/cpu0/power/energy_perf_bias", "6");
  let config: DaemonConfig = toml::from_str(
    r#"
[[rule]]
name = "partial"
priority = 1
cpu.for = [0, 1, 0]
cpu.governor = "performance"
[[rule]]
name = "whole"
priority = 2
cpu.for = [0, 1, 2]
cpu.governor = "performance"
[[rule]]
name = "local"
priority = 3
cpu.for = [0]
cpu.energy-perf-bias = "balance-power"
"#,
  )
  .unwrap();
  let inventory = CpuInventory::scan().unwrap();
  let diagnostics = config.verify_cpu_hardware(&inventory.devices);
  assert_eq!(diagnostics.len(), 1);
  assert_eq!(diagnostics[0].rule, "partial");
  assert_eq!(diagnostics[0].field, "cpu.for");
  assert_eq!(
    diagnostics[0].message,
    "policy0 also affects CPUs [2] outside cpu.for"
  );

  fs::remove_dir_all(fixture.path("/sys/devices/system/cpu/cpu2")).unwrap();
  let inventory = CpuInventory::scan().unwrap();
  let offline = config.verify_cpu_hardware(&inventory.devices);
  assert_eq!(offline[0], diagnostics[0]);
  assert_eq!(offline.len(), 2);
  assert_eq!(offline[1].rule, "whole");
  assert!(offline[1].message.contains("not discovered"));
}

#[test]
fn hardware_diagnostics_distinguish_unknown_and_unavailable_controls() {
  let fixture = SystemFixture::new();
  let policy = fixture.policy(0, &[0], "acpi-cpufreq");
  let unknown = fixture.policy(1, &[1], "acpi-cpufreq");
  fs::remove_file(unknown.join("scaling_available_governors")).unwrap();
  fixture.cpu_telemetry(&[0, 1, 2]);
  fixture.write("/sys/devices/system/cpu/cpu2/power/energy_perf_bias", "6");
  let config: DaemonConfig = toml::from_str(
    r#"
[[rule]]
name = "unsupported"
priority = 1
cpu.for = [0, 0]
cpu.governor = "ondemand"
cpu.frequency-mhz-minimum = 4000
[[rule]]
name = "unknown"
priority = 2
cpu.for = [1]
cpu.governor = "performance"
[[rule]]
name = "no-cpufreq"
priority = 3
cpu.for = [2]
cpu.energy-performance-preference = "power"
cpu.energy-perf-bias = "balance-power"
[[rule]]
name = "missing"
priority = 4
cpu.for = [9]
cpu.governor = "performance"
[[rule]]
name = "disabled"
priority = 5
if = false
cpu.governor = "missing"
[[rule]]
name = "dynamic"
priority = 6
cpu.for = ["%cpu-core-count"]
cpu.governor = "missing"
"#,
  )
  .unwrap();
  let inventory = CpuInventory::scan().unwrap();
  assert_eq!(inventory.failures, Vec::<String>::new());
  let diagnostics = config.verify_cpu_hardware(&inventory.devices);
  let fields: Vec<_> = diagnostics
    .iter()
    .map(|d| (d.rule.as_str(), d.field.as_str()))
    .collect();
  assert_eq!(fields, [
    ("unsupported", "cpu.governor"),
    ("unsupported", "cpu.frequency-mhz-minimum"),
    ("unknown", "cpu.governor"),
    ("no-cpufreq", "cpu.energy-performance-preference"),
    ("missing", "cpu.for"),
  ]);
  assert!(diagnostics[1].message.contains("outside hardware bounds"));
  assert!(diagnostics[2].message.contains("unknown"));
  assert!(diagnostics[3].message.contains("unavailable"));
  assert!(diagnostics[4].message.contains("not discovered"));
  for name in ["scaling_governor", "scaling_min_freq", "scaling_max_freq"] {
    assert_eq!(fixture.write_count(policy.join(name)), 0);
  }
}

#[test]
fn numeric_epp_verification_requires_the_driver_and_control() {
  let fixture = SystemFixture::new();
  let policy = fixture.policy(0, &[0], "intel_pstate");
  fixture.cpu_telemetry(&[0]);
  let config: DaemonConfig = toml::from_str(
    r#"
[[rule]]
name = "numeric"
priority = 1
cpu.energy-performance-preference = 123
cpu.frequency-mhz-minimum = 800
cpu.frequency-mhz-maximum = 3000
"#,
  )
  .unwrap();
  let inventory = CpuInventory::scan().unwrap();
  assert_eq!(config.verify_cpu_hardware(&inventory.devices), []);
  fixture.write(policy.join("scaling_driver"), "acpi-cpufreq");
  let inventory = CpuInventory::scan().unwrap();
  let diagnostics = config.verify_cpu_hardware(&inventory.devices);
  assert_eq!(diagnostics.len(), 1);
  assert!(diagnostics[0].message.contains("P-State"));
  fs::remove_file(policy.join("energy_performance_preference")).unwrap();
  let inventory = CpuInventory::scan().unwrap();
  let diagnostics = config.verify_cpu_hardware(&inventory.devices);
  assert_eq!(diagnostics.len(), 1);
  assert!(diagnostics[0].message.contains("unavailable"));
}

#[test]
fn audio_verification_checks_each_requested_control() {
  let fixture = SystemFixture::new();
  let config: DaemonConfig = toml::from_str(
    r"[[rule]]
name='audio'
priority=1
audio.timeout-seconds=10
audio.reset-controller=true
[[rule]]
name='disabled'
priority=2
if=false
audio.timeout-seconds=10",
  )
  .unwrap();

  let diagnostics = config.verify_audio_hardware();
  assert_eq!(diagnostics.len(), 2, "{diagnostics:?}");
  assert_eq!(diagnostics[0].field, "audio.timeout-seconds");
  assert_eq!(diagnostics[1].field, "audio.reset-controller");

  fixture.write("/sys/module/snd_hda_intel/parameters/power_save", "0");
  let diagnostics = config.verify_audio_hardware();
  assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
  assert_eq!(diagnostics[0].field, "audio.reset-controller");

  fixture.write(
    "/sys/module/snd_hda_intel/parameters/power_save_controller",
    "N",
  );
  assert_eq!(config.verify_audio_hardware(), []);
}

#[test]
fn fallback_selection_uses_source_but_validation_uses_destination() {
  let fixture = SystemFixture::new();
  let policy = fixture.policy(0, &[0], "intel_pstate");
  fixture.cpu_telemetry(&[0]);
  let config: DaemonConfig = toml::from_str(r#"
[[rule]]
name = "cross-invalid"
priority = 1
cpu.governor = { first-available-energy-performance-preference = ["power", "performance"] }
[[rule]]
name = "source-skips-unavailable"
priority = 2
cpu.governor = { first-available-energy-performance-preference = ["powersave", "performance"] }
[[rule]]
name = "same-control"
priority = 3
cpu.governor = { first-available-governor = ["missing", "powersave"] }
[[rule]]
name = "epp-destination"
priority = 4
cpu.energy-performance-preference = { first-available-governor = ["powersave", "performance"] }
[[rule]]
name = "cross-valid"
priority = 5
cpu.energy-performance-preference = { first-available-governor = ["missing", "performance"] }
"#).unwrap();
  assert_eq!(config.verify_static(), []);
  let inventory = CpuInventory::scan().unwrap();
  let diagnostics = config.verify_cpu_hardware(&inventory.devices);
  let fields: Vec<_> = diagnostics
    .iter()
    .map(|diagnostic| (diagnostic.rule.as_str(), diagnostic.field.as_str()))
    .collect();
  assert_eq!(fields, [
    ("cross-invalid", "cpu.governor"),
    ("epp-destination", "cpu.energy-performance-preference"),
  ]);
  assert!(diagnostics[0].message.contains("power"));
  assert!(diagnostics[1].message.contains("powersave"));
  assert_eq!(fixture.write_count(policy.join("scaling_governor")), 0);
  assert_eq!(
    fixture.write_count(policy.join("energy_performance_preference")),
    0
  );
}

#[test]
fn discovery_failures_are_errors_not_empty_inventories() {
  for (device, root, verify) in DEVICE_VERIFIERS {
    let fixture = hardware_fixture();
    let config = rule_config(&format!("{device}.for=['absent']"));
    let diagnostics = verify(&config).unwrap();
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].field, format!("{device}.for"));
    assert!(config.verify_hardware().is_ok());
    fs::remove_dir_all(fixture.path(root)).unwrap();
    fixture.write(root, "not a directory");
    for error in [verify(&config), config.verify_hardware()] {
      assert_eq!(
        error
          .unwrap_err()
          .downcast_ref::<io::Error>()
          .unwrap()
          .kind(),
        ErrorKind::NotADirectory,
        "{device}"
      );
    }
  }
}

#[test]
fn missing_required_inventory_roots_fail_discovery() {
  let fixture = SystemFixture::new();
  for root in ["/sys/block", "/sys/bus/usb/devices", "/sys/class/drm"] {
    fs::remove_dir(fixture.path(root)).unwrap();
  }
  assert!(DiskInventory::scan().is_err());
  assert!(UsbInventory::scan().is_err());
  assert!(GpuInventory::scan().is_err());
  let devices = UncoreInventory::scan().unwrap().devices;
  assert!(devices.is_empty(), "unexpected uncore devices: {devices:?}");
}

#[test]
fn selectors_skip_disabled_and_dynamic_rules() {
  let _fixture = hardware_fixture();
  for (device, _, verify) in DEVICE_VERIFIERS {
    let config: DaemonConfig = toml::from_str(&format!(
      r"
[[rule]]
name='enabled'
priority=1
{device}.for=['absent']
[[rule]]
name='disabled'
priority=2
if=false
{device}.for=['absent']
[[rule]]
name='dynamic'
priority=3
{device}.for=[{{if='?discharging', then='absent', else='other'}}]
[[rule]]
name='partly-dynamic'
priority=4
{device}.for=['absent', '$power-profile-preference']
"
    ))
    .unwrap();
    let diagnostics = verify(&config).unwrap();
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].rule, "enabled");
    assert_eq!(diagnostics[0].field, format!("{device}.for"));
  }
}

#[test]
fn partial_discovery_rejects_verification_without_writes() {
  let fixture = SystemFixture::new();
  fixture.write("/sys/block/sda/removable", "0");
  fixture.write("/sys/block/sda/queue/read_ahead_kb", "128");
  fixture.write("/sys/block/sdb/queue/read_ahead_kb", "128");
  let inventory = DiskInventory::scan().unwrap();
  assert_eq!(inventory.devices.len(), 1);
  assert_eq!(inventory.devices[0].name, "sda");
  assert_eq!(inventory.failures.len(), 1);
  assert_eq!(Disk::all().unwrap().len(), 1);
  assert!(
    rule_config("disk.readahead-kib=256")
      .verify_disk_hardware()
      .is_err()
  );
  assert_eq!(fixture.write_count("/sys/block/sda/queue/read_ahead_kb"), 0);

  fixture.write("/sys/bus/usb/devices/1-1/idVendor", "1234");
  fixture.write("/sys/bus/usb/devices/1-2/idVendor", "1234");
  fixture.fail_read(
    "/sys/bus/usb/devices/1-2/idVendor",
    ErrorKind::PermissionDenied,
  );
  let inventory = UsbInventory::scan().unwrap();
  assert_eq!(inventory.devices.len(), 1);
  assert_eq!(inventory.failures.len(), 1);
  assert_eq!(UsbDevice::all().unwrap().len(), 1);
  assert!(
    rule_config("usb.autosuspend=true")
      .verify_usb_hardware()
      .is_err()
  );

  uncore(&fixture, "package_00_die_00");
  fixture.write(
    "/sys/devices/system/cpu/intel_uncore_frequency/package_01_die_00/\
     min_freq_khz",
    "800",
  );
  let inventory = UncoreInventory::scan().unwrap();
  assert_eq!(inventory.devices.len(), 1);
  assert_eq!(inventory.failures.len(), 1);
  assert_eq!(Uncore::all().unwrap().len(), 1);
  assert!(
    rule_config("uncore.frequency-khz-minimum=1000")
      .verify_uncore_hardware()
      .is_err()
  );
  assert_eq!(
    fixture.write_count(
      "/sys/devices/system/cpu/intel_uncore_frequency/package_00_die_00/\
       min_freq_khz"
    ),
    0
  );
}

#[test]
fn drm_inventory_keeps_unsupported_cards_and_rejects_dangling_cards() {
  let fixture = SystemFixture::new();
  fs::create_dir_all(fixture.path("/sys/class/drm/card0")).unwrap();
  symlink("missing-card", fixture.path("/sys/class/drm/card1")).unwrap();
  symlink(
    "missing-connector",
    fixture.path("/sys/class/drm/card0-eDP-1"),
  )
  .unwrap();
  let inventory = GpuInventory::scan().unwrap();
  assert_eq!(inventory.devices.len(), 1);
  assert_eq!(inventory.failures.len(), 1);
  assert_eq!(Gpu::all().unwrap().len(), 1);
  let config = rule_config("gpu.panel-power-savings=1");
  assert!(config.verify_gpu_hardware().is_err());
  fs::remove_file(fixture.path("/sys/class/drm/card1")).unwrap();
  let diagnostics = config.verify_gpu_hardware().unwrap();
  assert_eq!(diagnostics.len(), 1);
  assert_eq!(diagnostics[0].field, "gpu.panel-power-savings");
}

#[test]
fn scheduler_warnings_distinguish_failure_modes() {
  let fixture = SystemFixture::new();
  fixture.write("/sys/block/sda/removable", "0");
  let config = rule_config("disk.scheduler='bfq'");
  let path = "/sys/block/sda/queue/scheduler";
  let message = || {
    let diagnostics = config.verify_disk_hardware().unwrap();
    assert_eq!(diagnostics.len(), 1);
    diagnostics[0].message.clone()
  };
  assert!(message().contains("unavailable"));
  fixture.write(path, "[none] mq-deadline");
  assert!(message().contains("unsupported"));
  fixture.fail_read(path, ErrorKind::PermissionDenied);
  assert!(message().contains("unknown"));
  fixture.clear_io(path);
  fixture.write(path, "none [bfq]");
  assert_eq!(config.verify_disk_hardware().unwrap(), []);
  assert_eq!(
    fs::read_to_string(fixture.path(path)).unwrap(),
    "none [bfq]"
  );
  assert_eq!(fixture.write_count(path), 0);
}

#[test]
fn disk_requested_controls_respect_selection_and_optional_reads() {
  let fixture = hardware_fixture();
  fixture.write("/sys/block/sda/removable", "0");
  fixture.write("/sys/block/sda/queue/read_ahead_kb", "128");
  for selector in ["", "disk.for=['sda']\n"] {
    let config = rule_config(&format!("{selector}disk.scheduler='none'"));
    let diagnostics = config.verify_disk_hardware().unwrap();
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].field, "disk.scheduler");
    fixture.write("/sys/block/sda/queue/scheduler", "[none] mq-deadline");
    fixture.fail_read(
      "/sys/block/sda/queue/scheduler",
      ErrorKind::PermissionDenied,
    );
    let diagnostics = config.verify_disk_hardware().unwrap();
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].field, "disk.scheduler");
    for fields in [
      format!("if=false\n{selector}disk.scheduler='none'"),
      format!("{selector}disk.readahead-kib=256"),
    ] {
      assert_eq!(rule_config(&fields).verify_disk_hardware().unwrap(), []);
    }
    fixture.clear_io("/sys/block/sda/queue/scheduler");
    fs::remove_file(fixture.path("/sys/block/sda/queue/scheduler")).unwrap();
  }
  for selector in [
    "{if='?discharging', then='sda', else='other'}",
    "'sda', {if='?discharging', then='sda', else='other'}",
    "",
  ] {
    assert_eq!(
      rule_config(&format!("disk.for=[{selector}]\ndisk.scheduler='none'"))
        .verify_disk_hardware()
        .unwrap(),
      []
    );
  }
}

#[test]
fn gpu_requested_controls_respect_selection_and_optional_reads() {
  let fixture = hardware_fixture();
  let panel = "/sys/class/drm/card0/card0-eDP-1/amdgpu/panel_power_savings";
  fixture.write("/sys/class/drm/card0/device/power_method", "profile");
  fixture.write("/sys/class/drm/card0/device/power_profile", "auto");
  for selector in ["", "gpu.for=['card0']\n"] {
    let config = rule_config(&format!("{selector}gpu.panel-power-savings=1"));
    let diagnostics = config.verify_gpu_hardware().unwrap();
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].field, "gpu.panel-power-savings");
    fixture.write(panel, "1");
    fixture.fail_read(panel, ErrorKind::PermissionDenied);
    let diagnostics = config.verify_gpu_hardware().unwrap();
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].field, "gpu.panel-power-savings");
    for fields in [
      format!("if=false\n{selector}gpu.panel-power-savings=1"),
      format!("{selector}gpu.radeon-powersave='auto'"),
    ] {
      assert_eq!(rule_config(&fields).verify_gpu_hardware().unwrap(), []);
    }
    fixture.clear_io(panel);
    fs::remove_file(fixture.path(panel)).unwrap();
  }
  for selector in [
    "{if='?discharging', then='card0', else='other'}",
    "'card0', {if='?discharging', then='card0', else='other'}",
    "",
  ] {
    assert_eq!(
      rule_config(&format!("gpu.for=[{selector}]\ngpu.panel-power-savings=1"))
        .verify_gpu_hardware()
        .unwrap(),
      []
    );
  }
}

#[test]
fn uncore_verification_checks_selected_controls_without_writes() {
  let fixture = hardware_fixture();
  let root = "/sys/devices/system/cpu/intel_uncore_frequency/package_00_die_00";
  let maximum = format!("{root}/max_freq_khz");
  uncore(&fixture, "package_00_die_00");
  for fields in [
    "uncore.frequency-khz-maximum=2000",
    "uncore.for=['package_00_die_00']\nuncore.frequency-khz-maximum=2000",
    "if=false\nuncore.for=['missing']\nuncore.frequency-khz-maximum=2000",
    r"uncore.for = [{ if = '?discharging', then = 'missing', else = 'other' }]
uncore.frequency-khz-maximum = 2000",
    "uncore.for=[]\nuncore.frequency-khz-maximum=2000",
  ] {
    assert_eq!(rule_config(fields).verify_uncore_hardware().unwrap(), []);
  }
  let config = rule_config("uncore.frequency-khz-maximum=2000");
  fs::remove_file(fixture.path(&maximum)).unwrap();
  assert!(config.verify_uncore_hardware().is_err());
  fixture.write(&maximum, "3000");
  fixture.fail_read(&maximum, ErrorKind::PermissionDenied);
  assert!(config.verify_uncore_hardware().is_err());
  fixture.clear_io(&maximum);
  assert_eq!(config.verify_uncore_hardware().unwrap(), []);
  assert_eq!(fixture.write_count(format!("{root}/min_freq_khz")), 0);
  assert_eq!(fixture.write_count(&maximum), 0);
}

#[test]
fn checks_requested_usb_gpu_and_uncore_controls() {
  let fixture = SystemFixture::new();
  fixture.write("/sys/bus/usb/devices/1-1/idVendor", "1234");
  fixture.write("/sys/bus/usb/devices/1-1/power/control", "on");
  fixture.write("/sys/class/drm/card0/device/power_method", "profile");
  uncore(&fixture, "package_00_die_00");

  assert_eq!(
    rule_config("usb.autosuspend=true")
      .verify_usb_hardware()
      .unwrap(),
    []
  );
  let diagnostics = rule_config("usb.autosuspend-delay-seconds=1")
    .verify_usb_hardware()
    .unwrap();
  assert_eq!(diagnostics.len(), 1);
  assert_eq!(diagnostics[0].field, "usb.autosuspend-delay-seconds");

  let diagnostics = rule_config("gpu.radeon-powersave='dpm-battery'")
    .verify_gpu_hardware()
    .unwrap();
  assert_eq!(diagnostics.len(), 1);
  assert_eq!(diagnostics[0].field, "gpu.radeon-powersave");
  let unsupported = rule_config("gpu.radeon-powersave='invalid'")
    .verify_gpu_hardware()
    .unwrap();
  assert_eq!(unsupported.len(), 1);
  assert!(unsupported[0].message.contains("unsupported"));
  assert_eq!(
    rule_config("gpu.radeon-powersave='dynpm'")
      .verify_gpu_hardware()
      .unwrap(),
    []
  );

  let diagnostics =
    rule_config("uncore.frequency-khz-minimum={maximum=[1000,4000]}")
      .verify_uncore_hardware()
      .unwrap();
  assert_eq!(diagnostics.len(), 1);
  assert_eq!(diagnostics[0].field, "uncore.frequency-khz-minimum");
  assert_eq!(
    fixture.write_count("/sys/bus/usb/devices/1-1/power/control"),
    0
  );
  assert_eq!(
    fixture.write_count("/sys/class/drm/card0/device/power_method"),
    0
  );
}

#[test]
fn configured_global_controls_report_missing_or_unreadable_without_writes() {
  let fixture = SystemFixture::new();
  let vm = "/proc/sys/vm/dirty_ratio";
  let audio = "/sys/module/snd_hda_intel/parameters/power_save";
  let pstate = "/sys/devices/system/cpu/intel_pstate/min_perf_pct";
  for path in [vm, audio, pstate] {
    fixture.write(path, "10");
    fixture.fail_read(path, ErrorKind::PermissionDenied);
  }

  fixture.write("/proc/sys/vm/dirty_background_ratio", "10");
  let config = rule_config(
    r"vm.dirty-ratio=20
vm.dirty-background-ratio=10
audio.timeout-seconds=1
cpu.pstate-min-performance-percent=20",
  );

  let vm_diagnostics = config.verify_vm_hardware();
  assert_eq!(vm_diagnostics.len(), 2);
  assert!(vm_diagnostics.iter().any(|diagnostic| {
    diagnostic.field == "vm.dirty-ratio"
      && diagnostic.message.contains("unknown")
  }));

  assert!(vm_diagnostics.iter().any(|diagnostic| {
    diagnostic.field == "vm.dirty-background-ratio"
      && diagnostic.message.contains("dirty_background_bytes")
  }));

  let audio_diagnostics = config.verify_audio_hardware();
  assert_eq!(audio_diagnostics.len(), 1);
  assert!(audio_diagnostics[0].message.contains("unknown"));

  let cpu_diagnostics = config.verify_cpu_hardware(&[]);
  assert_eq!(cpu_diagnostics.len(), 1);
  assert!(cpu_diagnostics[0].message.contains("unknown"));

  for path in [vm, audio, pstate] {
    assert_eq!(fixture.write_count(path), 0);
    assert_eq!(fs::read_to_string(fixture.path(path)).unwrap(), "10");
  }
}

#[test]
fn dynamic_selectors_defer_local_checks_only() {
  let _fixture = SystemFixture::new();
  let config = rule_config(
    r"cpu.for=[{if='?discharging',then=0,else=1}]
cpu.governor='missing'
cpu.pstate-min-performance-percent=20
cpu.pstate-max-performance-percent=80
cpu.dma-latency-us=10
cpu.turbo=true
disk.for=['missing','$power-profile-preference']
disk.scheduler='missing'
disk.alpm='min_power'
power.for=['missing','$power-profile-preference']
power.charge-threshold-end=80
power.platform-profile='balanced'",
  );
  let cpu = config.verify_cpu_hardware(&[]);
  let fields: Vec<_> = cpu
    .iter()
    .map(|diagnostic| diagnostic.field.as_str())
    .collect();
  assert_eq!(fields, [
    "cpu.pstate-min-performance-percent",
    "cpu.pstate-max-performance-percent",
    "cpu.turbo",
    "cpu.dma-latency-us"
  ]);
  let disk = config.verify_disk_hardware().unwrap();
  assert_eq!(disk.len(), 1);
  assert_eq!(disk[0].field, "disk.alpm");
  assert_eq!(config.verify_power_hardware(&[]), []);
  let platform = config.verify_platform_hardware();
  assert_eq!(platform.len(), 1);
  assert_eq!(platform[0].field, "power.platform-profile");
  let mut disabled = config;
  disabled.rules[0].condition = Expression::Boolean(false);
  assert_eq!(disabled.verify_cpu_hardware(&[]), []);
  assert_eq!(disabled.verify_disk_hardware().unwrap(), []);
  assert_eq!(disabled.verify_platform_hardware(), []);
}

#[test]
fn statically_unset_actions_skip_hardware_checks() {
  let fixture = SystemFixture::new();
  fixture.write("/sys/block/sda/removable", "0");
  fixture.write("/sys/bus/usb/devices/1-1/idVendor", "1234");
  fs::create_dir_all(fixture.path("/sys/class/drm/card0")).unwrap();
  fixture.policy(0, &[0, 1], "acpi-cpufreq");
  fixture.cpu_telemetry(&[0, 1]);
  let config = rule_config(
    r"cpu.for=[0]
cpu.turbo={if=false,then=true}
cpu.pstate-min-performance-percent={if=false,then=20}
cpu.pstate-max-performance-percent={if=false,then=80}
cpu.dma-latency-us={if=false,then=10}
cpu.pm-qos-resume-latency-us={if=false,then=10}
cpu.frequency-mhz-minimum={if=false,then=800}
cpu.frequency-mhz-maximum={if=false,then=3000}
cpu.energy-performance-preference={if=false,then='power'}
cpu.energy-perf-bias={if=false,then='power'}
cpu.governor={if=false,then='missing'}

disk.scheduler={if=false,then='missing'}
disk.readahead-kib={if=false,then=128}
disk.apm={if=false,then=10}
disk.spindown={if=false,then=10}
disk.alpm={if=false,then='min_power'}

usb.autosuspend={if=false,then=true}
usb.autosuspend-delay-seconds={if=false,then=1}

gpu.panel-power-savings={if=false,then=1}
gpu.radeon-powersave={if=false,then='low'}

uncore.frequency-khz-minimum={if=false,then=1000}
uncore.frequency-khz-maximum={if=false,then=2000}

vm.dirty-ratio={if=false,then=20}
vm.transparent-hugepages={if=false,then='always'}
vm.transparent-hugepage-defrag={if=false,then='always'}

audio.timeout-seconds={if=false,then=1}
audio.reset-controller={if=false,then=true}

power.platform-profile={if=false,then='balanced'}
power.charge-threshold-end={if=false,then=80}",
  );
  assert_eq!(config.verify_cpu_hardware(&Cpu::all().unwrap()), []);
  for (_, _, verify) in DEVICE_VERIFIERS {
    assert_eq!(verify(&config).unwrap(), []);
  }
  assert_eq!(config.verify_vm_hardware(), []);
  assert_eq!(config.verify_audio_hardware(), []);
  assert_eq!(config.verify_platform_hardware(), []);
  assert_eq!(config.verify_power_hardware(&[]), []);
}

#[test]
fn dynamic_actions_still_check_control_availability() {
  let fixture = SystemFixture::new();
  fixture.write("/sys/bus/usb/devices/1-1/idVendor", "1234");
  let config = rule_config(
    r"usb.autosuspend='?discharging'
vm.dirty-ratio='%cpu-core-count'
audio.timeout-seconds='%cpu-core-count'
cpu.pstate-min-performance-percent='%cpu-core-count'",
  );
  for (diagnostics, field) in [
    (config.verify_usb_hardware().unwrap(), "usb.autosuspend"),
    (config.verify_vm_hardware(), "vm.dirty-ratio"),
    (config.verify_audio_hardware(), "audio.timeout-seconds"),
    (
      config.verify_cpu_hardware(&[]),
      "cpu.pstate-min-performance-percent",
    ),
  ] {
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].field, field);
  }
}
