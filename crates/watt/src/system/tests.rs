use std::{
  collections::HashSet,
  fs as stdfs,
  future::pending,
  io::ErrorKind,
  os::unix::fs::symlink,
};

use dbus::{
  Message,
  arg::{
    PropMap,
    prop_cast,
  },
  message::MatchRule,
  nonblock::{
    Proxy,
    SyncConnection,
    stdintf::org_freedesktop_dbus::Properties as _,
  },
};
use futures_channel::mpsc::UnboundedReceiver;
use futures_util::StreamExt as _;
use tokio::{
  task::{
    JoinHandle,
    yield_now,
  },
  time::timeout,
};

use super::*;
use crate::{
  audio,
  dbus::{
    ppd,
    test_support::{
      TestBus,
      TestConnection,
    },
    watt,
  },
  profile::PowerProfile,
  test_support::SystemFixture,
};

fn begin_managed_settings_iteration() -> fs::SettingsGuard {
  let guard = fs::manage_settings();
  fs::begin_settings_iteration();
  guard
}

#[tokio::test]
async fn closed_reload_channel_still_allows_polling() {
  let (sender, mut receiver) = mpsc::channel(1);
  drop(sender);
  let shutdown = pending::<misstep::Result<()>>();
  let reload = pending::<misstep::Result<()>>();
  tokio::pin!(shutdown, reload);
  let delay = Duration::from_millis(5);
  let started = Instant::now();
  let event = timeout(
    Duration::from_secs(1),
    next_daemon_event(shutdown.as_mut(), reload.as_mut(), &mut receiver, delay),
  )
  .await
  .expect("closed reload channel must not stall polling")
  .expect("closed reload channel must not terminate tuning");
  assert!(matches!(event, DaemonEvent::Poll));
  assert!(started.elapsed() >= delay);
}

#[test]
fn thermal_threshold_reports_only_hot_systems() {
  let _fixture = SystemFixture::new();
  let mut system = System::default();
  let failures = RuntimeFailures::default();
  assert_eq!(
    detect_performance_degradation(&system, &failures, Some(90)),
    None
  );
  system.cpu_temperatures.insert(0, 95.0);
  assert_eq!(
    detect_performance_degradation(&system, &failures, Some(90)).as_deref(),
    Some("high-operating-temperature")
  );
}

#[test]
fn setting_cpus_lists_every_cpu_sharing_a_policy() {
  let fixture = SystemFixture::new();
  let policy = fixture.policy(0, &[0, 1], "intel_pstate");
  fixture.cpu_telemetry(&[0, 1]);
  let system = fixture_cpu_system();
  let mut state = DaemonState::new(String::new(), &[]);
  state.update_system(&system, Vec::new(), None, &RuntimeFailures::default());
  assert_eq!(state.setting_cpus(&policy.join("scaling_governor")), [0, 1]);
  assert_eq!(
    state.setting_cpus(
      &fixture.path("/sys/devices/system/cpu/cpu1/power/energy_perf_bias")
    ),
    [1]
  );
  assert_eq!(
    state.setting_cpus(&fixture.path("/proc/sys/vm/dirty_ratio")),
    Vec::<u32>::new()
  );
}

#[test]
fn only_external_turbo_restriction_degrades_performance() {
  let fixture = SystemFixture::new();
  let no_turbo = "/sys/devices/system/cpu/intel_pstate/no_turbo";
  fixture.write(no_turbo, "0");
  let system = System::default();
  let _settings = fs::manage_settings();
  let mut failures = RuntimeFailures::default();
  let mut dma_latency = cpu::DmaLatency::default();
  for (turbo, external, value, expected) in [
    (Some(false), None, "1", None),
    (None, None, "0", None),
    (None, Some("1"), "1", Some("turbo-disabled")),
    (None, Some("0"), "0", None),
  ] {
    if let Some(external) = external {
      fixture.write(no_turbo, external);
    }
    failures.begin_iteration();
    let now = Instant::now();
    let eval = system.eval_state(
      now,
      now,
      PowerProfile::Performance,
      true,
      &system.cpu_history(now),
    );
    let mut actions = config::EvaluatedRule::empty(&eval);
    actions.cpu_global.turbo = turbo.map(Into::into);
    apply_actions(actions, &mut failures, &mut dma_latency);
    failures.finish_iteration();
    assert!(failures.errors.is_empty());
    assert_eq!(
      stdfs::read_to_string(fixture.path(no_turbo)).unwrap(),
      value
    );
    assert_eq!(
      detect_performance_degradation(&system, &failures, None).as_deref(),
      expected,
    );
  }
}

#[tokio::test]
async fn boost_degradation_notifies_clients_and_recovers() {
  let fixture = SystemFixture::new();
  let first = fixture.policy(0, &[0], "amd-pstate-epp").join("boost");
  let second = fixture.policy(1, &[1], "amd-pstate-epp").join("boost");
  fixture.cpu_telemetry(&[0, 1]);
  fixture.write(&first, "0");
  fixture.write(&second, "0");
  let system = fixture_cpu_system();
  let bus = TestBus::new();
  timeout(Duration::from_secs(10), async {
    let state = Arc::new(RwLock::new(DaemonState::new(String::new(), &[])));
    let (server, client, proxy) = start_watt_server(&bus, &state).await;
    let ppd = Proxy::new(
      "net.hadess.PowerProfiles",
      "/net/hadess/PowerProfiles",
      Duration::from_secs(5),
      Arc::clone(&client.connection),
    );
    let property_match = client
      .connection
      .add_match(MatchRule::new_signal(
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
      ))
      .await
      .unwrap();
    let (_property_match, mut property_changes) = property_match.msg_stream();
    assert_eq!(
      proxy
        .get::<u32>(watt::INTERFACE, "ErrorCount")
        .await
        .unwrap(),
      0
    );
    assert_eq!(
      proxy
        .get::<String>(watt::INTERFACE, "LatestError")
        .await
        .unwrap(),
      ""
    );
    assert_eq!(
      ppd
        .get::<String>(ppd::INTERFACE, "PerformanceDegraded")
        .await
        .unwrap(),
      ""
    );
    let initial: Vec<PropMap> = proxy
      .get(watt::INTERFACE, "DegradedConditions")
      .await
      .unwrap();
    assert!(initial.is_empty());

    let _settings = fs::manage_settings();
    let mut failures = RuntimeFailures::default();
    let mut dma_latency = cpu::DmaLatency::default();
    fixture.write_result(&first, Err(ErrorKind::PermissionDenied));
    for (expected_conditions, expected_reason) in [(1, "policy-error"), (0, "")]
    {
      failures.begin_iteration();
      let now = Instant::now();
      let eval = system.eval_state(
        now,
        now,
        PowerProfile::Performance,
        true,
        &system.cpu_history(now),
      );
      let mut actions = config::EvaluatedRule::empty(&eval);
      actions.cpu_global.turbo = Some(true.into());
      apply_actions(actions, &mut failures, &mut dma_latency);
      failures.finish_iteration();
      let degraded = detect_performance_degradation(&system, &failures, None);
      {
        let mut state = state.write().await;
        state.update_system(&system, Vec::new(), degraded, &failures);
        state.set_active_profile(PowerProfile::PowerSaver).unwrap();
        assert!(state.performance_degraded().is_none());
        state.set_active_profile(PowerProfile::Performance).unwrap();
      }
      wait_property_changes(&mut property_changes, &[
        (watt::INTERFACE, "ErrorCount"),
        (watt::INTERFACE, "LatestError"),
        (watt::INTERFACE, "PerformanceDegraded"),
        (watt::INTERFACE, "DegradedConditions"),
        (ppd::INTERFACE, "PerformanceDegraded"),
      ])
      .await;
      assert_eq!(
        proxy
          .get::<u32>(watt::INTERFACE, "ErrorCount")
          .await
          .unwrap(),
        u32::try_from(expected_conditions).unwrap()
      );
      let latest = proxy
        .get::<String>(watt::INTERFACE, "LatestError")
        .await
        .unwrap();
      assert_eq!(latest.is_empty(), expected_conditions == 0);
      let conditions: Vec<PropMap> = proxy
        .get(watt::INTERFACE, "DegradedConditions")
        .await
        .unwrap();
      assert_eq!(conditions.len(), expected_conditions);
      assert_eq!(
        ppd
          .get::<String>(ppd::INTERFACE, "PerformanceDegraded")
          .await
          .unwrap(),
        expected_reason,
      );
      assert_eq!(stdfs::read_to_string(&second).unwrap(), "1");
      for condition in &conditions {
        assert_eq!(
          prop_cast::<String>(condition, "context").unwrap(),
          "global CPU application"
        );
        let message = prop_cast::<String>(condition, "message").unwrap();
        assert!(message.contains(first.to_str().unwrap()), "{message}");
      }
      fixture.clear_io(&first);
    }
    assert_eq!(stdfs::read_to_string(&first).unwrap(), "1");
    server.abort();
  })
  .await
  .expect("boost degradation notification timed out");
}

async fn start_watt_server(
  bus: &TestBus,
  state: &Arc<RwLock<DaemonState>>,
) -> (
  JoinHandle<Result<(), dbus::Error>>,
  TestConnection,
  Proxy<'static, Arc<SyncConnection>>,
) {
  let (resource, connection) = bus.raw_connection();
  let client = bus.connect();
  let state = Arc::clone(state);
  let server = tokio::spawn(async move {
    // Keep the notification channels open for the lifetime of the server.
    let (_updates, applied_rules) = watch::channel(Vec::new());
    let (_reloads, reload_results) = broadcast::channel(64);
    server::run_connection(
      connection,
      state,
      applied_rules,
      mpsc::channel(1).0,
      reload_results,
      resource,
    )
    .await
  });
  wait_native_service(&client.connection).await;
  let proxy = Proxy::new(
    watt::INTERFACE,
    watt::PATH,
    Duration::from_secs(5),
    Arc::clone(&client.connection),
  );
  (server, client, proxy)
}

async fn wait_native_service(connection: &Arc<SyncConnection>) {
  let bus = Proxy::new(
    "org.freedesktop.DBus",
    "/org/freedesktop/DBus",
    Duration::from_secs(5),
    Arc::clone(connection),
  );
  loop {
    let (owned,): (bool,) = bus
      .method_call(
        "org.freedesktop.DBus",
        "NameHasOwner",
        ("dev.notashelf.Watt",),
      )
      .await
      .unwrap();
    if owned {
      return;
    }
    yield_now().await;
  }
}

async fn wait_property_changes(
  changes: &mut UnboundedReceiver<Message>,
  expected: &[(&str, &str)],
) {
  let mut remaining: HashSet<_> = expected
    .iter()
    .map(|(interface, property)| {
      ((*interface).to_owned(), (*property).to_owned())
    })
    .collect();
  while !remaining.is_empty() {
    let message = changes.next().await.unwrap();
    let (interface, changed, invalidated): (String, PropMap, Vec<String>) =
      message.read3().unwrap();
    for property in changed.keys().chain(&invalidated) {
      remaining.remove(&(interface.clone(), property.clone()));
    }
  }
}

async fn assert_selected_boost(
  proxy: &Proxy<'_, Arc<SyncConnection>>,
  expected: Option<(&str, bool, &str)>,
) {
  let (boost,): (PropMap,) = proxy
    .method_call(watt::INTERFACE, "GetBoostCapabilities", ())
    .await
    .unwrap();
  let (devices,): (Vec<PropMap>,) = proxy
    .method_call(watt::INTERFACE, "GetDeviceCapabilities", ())
    .await
    .unwrap();
  let paths: Vec<_> = devices
    .iter()
    .filter(|device| prop_cast::<String>(device, "name").unwrap() == "boost")
    .map(|device| prop_cast::<String>(device, "path").unwrap().clone())
    .collect();
  if let Some((scope, inverted, path)) = expected {
    assert_eq!(prop_cast::<String>(&boost, "scope").unwrap(), scope);
    assert_eq!(*prop_cast::<bool>(&boost, "inverted").unwrap(), inverted);
    assert_eq!(
      prop_cast::<Vec<String>>(&boost, "control-paths").unwrap(),
      &[path]
    );
    assert_eq!(paths, [path]);
  } else {
    assert!(boost.is_empty());
    assert_eq!(paths, Vec::<String>::new());
  }
}

#[tokio::test]
async fn boost_capabilities_track_published_snapshots() {
  let fixture = SystemFixture::new();
  let policy = fixture.policy(0, &[0], "amd-pstate-epp").join("boost");
  let global = "/sys/devices/system/cpu/intel_pstate/no_turbo";
  fixture.cpu_telemetry(&[0]);
  fixture.write(&policy, "1");
  fixture.write(global, "0");
  let mut system = System::default();
  let mut failures = RuntimeFailures::default();
  system.scan(&mut failures);
  let state = Arc::new(RwLock::new(DaemonState::new(String::new(), &[])));
  state
    .write()
    .await
    .update_system(&system, Vec::new(), None, &failures);
  let bus = TestBus::new();
  timeout(Duration::from_secs(10), async {
    let (server, client, proxy) = start_watt_server(&bus, &state).await;
    let mut rule =
      MatchRule::new_signal(watt::INTERFACE, "CapabilitiesChanged");
    rule.path = Some(watt::PATH.into());
    let (_signal_match, mut changes) = client
      .connection
      .add_match(rule)
      .await
      .unwrap()
      .msg_stream();
    let policy_path = policy.to_str().unwrap();
    let mut previous = Some(("global", true, global));
    assert_selected_boost(&proxy, previous).await;
    for selected in [
      Some(("policy", false, policy_path)),
      None,
      Some(("global", true, global)),
    ] {
      match selected {
        Some(("policy", ..)) => {
          stdfs::remove_file(fixture.path(global)).unwrap();
        },
        None => {
          stdfs::remove_file(&policy).unwrap();
        },
        Some(_) => fixture.write(global, "0"),
      }
      // Hardware mutations are not visible until the next published scan.
      assert_selected_boost(&proxy, previous).await;
      failures.begin_iteration();
      system.scan(&mut failures);
      failures.finish_iteration();
      state
        .write()
        .await
        .update_system(&system, Vec::new(), None, &failures);
      changes.next().await.unwrap();
      assert_selected_boost(&proxy, selected).await;
      let (cpus,): (Vec<PropMap>,) = proxy
        .method_call(watt::INTERFACE, "GetCpuCapabilities", ())
        .await
        .unwrap();
      assert_eq!(cpus.len(), 1);
      previous = selected;
    }
    assert_eq!(fixture.write_count(global), 0);
    server.abort();
  })
  .await
  .expect("boost snapshot notification timed out");
}

#[test]
fn failed_profile_persistence_preserves_preference_and_holds() {
  let directory = tempfile::tempdir().unwrap();
  let parent = directory.path().join("not-a-directory");
  stdfs::write(&parent, "occupied").unwrap();
  let mut state = DaemonState::new(String::new(), &[]);
  state.profile_state_path = Some(parent.join("profile.toml"));
  state.profile.set_preference(PowerProfile::Performance);
  let cookie = state.add_profile_hold(
    PowerProfile::PowerSaver,
    "battery".into(),
    "test".into(),
  );

  assert!(state.set_active_profile(PowerProfile::Balanced).is_err());
  assert_eq!(state.active_profile(), PowerProfile::PowerSaver);
  state.release_profile_hold(cookie).unwrap();
  assert_eq!(state.active_profile(), PowerProfile::Performance);
  assert_eq!(stdfs::read_to_string(parent).unwrap(), "occupied");
}

#[test]
fn renamed_gpu_and_uncore_aliases_keep_restoration_ownership() {
  let fixture = SystemFixture::new();
  let gpu = fixture.path("/sys/devices/drm/card0");
  let panel = gpu.join("card0-eDP-1/amdgpu/panel_power_savings");
  fixture.write(&panel, "0");
  let uncore = fixture.path("/sys/devices/uncore");
  for (name, value) in [
    ("initial_min_freq_khz", "800000"),
    ("initial_max_freq_khz", "3000000"),
    ("min_freq_khz", "800000"),
    ("max_freq_khz", "3000000"),
  ] {
    fixture.write(uncore.join(name), value);
  }
  let gpu_alias = fixture.path("/sys/class/drm/card0");
  let uncore_alias = fixture
    .path("/sys/devices/system/cpu/intel_uncore_frequency/package_00_die_00");
  for (target, alias) in [(&gpu, &gpu_alias), (&uncore, &uncore_alias)] {
    stdfs::create_dir_all(alias.parent().unwrap()).unwrap();
    symlink(target, alias).unwrap();
  }

  let mut system = System::default();
  system.scan_gpus().unwrap();
  system.scan_uncores().unwrap();
  let _managed = begin_managed_settings_iteration();
  system
    .gpus
    .iter()
    .next()
    .unwrap()
    .set_panel_power_savings(2)
    .unwrap();
  let uncore_min = uncore.join("min_freq_khz");
  let uncore_max = uncore.join("max_freq_khz");
  fixture.write_result(&uncore_min, Ok("1000000"));
  fixture.write_result(&uncore_max, Ok("2800000"));
  let device = system.uncores.iter().next().unwrap();
  device.set_min_khz(1_000_100).unwrap();
  device.set_max_khz(2_850_000).unwrap();

  stdfs::rename(&gpu_alias, gpu_alias.with_file_name("card1")).unwrap();
  stdfs::rename(
    &uncore_alias,
    uncore_alias.with_file_name("package_01_die_00"),
  )
  .unwrap();
  system.scan_gpus().unwrap();
  system.scan_uncores().unwrap();
  assert_eq!(fs::applied_settings().len(), 3);
  fixture.clear_io(&uncore_min);
  fixture.clear_io(&uncore_max);

  fs::begin_settings_iteration();
  assert!(fs::restore_unmanaged_settings().is_empty());
  assert_eq!(stdfs::read_to_string(panel).unwrap(), "0");
  assert_eq!(stdfs::read_to_string(uncore_min).unwrap(), "800000");
  assert_eq!(stdfs::read_to_string(uncore_max).unwrap(), "3000000");
}

#[test]
fn battery_alias_rename_preserves_threshold_restoration() {
  let fixture = SystemFixture::new();
  let battery = fixture.path("/sys/devices/battery");
  fixture.write(battery.join("type"), "Battery");
  fixture.write(battery.join("charge_control_start_threshold"), "40");
  let threshold = battery.join("charge_control_end_threshold");
  fixture.write(&threshold, "80");
  let alias = fixture.path("/sys/class/power_supply/BAT0");
  stdfs::create_dir_all(alias.parent().unwrap()).unwrap();
  symlink(&battery, &alias).unwrap();

  let mut system = System::default();
  system.scan_power_supplies().unwrap();
  let supply = system.power_supplies.iter().next().unwrap();
  assert_eq!(supply.name, "BAT0");
  let mut supply = supply.as_ref().clone();
  let _managed = begin_managed_settings_iteration();
  supply.set_charge_threshold_end(0.6).unwrap();

  stdfs::rename(&alias, alias.with_file_name("BAT1")).unwrap();
  system.scan_power_supplies().unwrap();
  assert_eq!(fs::applied_settings().len(), 1);

  fs::begin_settings_iteration();
  assert!(fs::restore_unmanaged_settings().is_empty());
  assert_eq!(stdfs::read_to_string(threshold).unwrap(), "80");
}

#[test]
fn partial_battery_scan_preserves_restoration_and_recovers() {
  let fixture = SystemFixture::new();
  let battery = fixture.path("/sys/class/power_supply/BAT0");
  let battery_type = battery.join("type");
  fixture.write(&battery_type, "Battery");
  fixture.write(battery.join("charge_control_start_threshold"), "40");
  let threshold = battery.join("charge_control_end_threshold");
  fixture.write(&threshold, "80");
  fixture.write("/sys/class/power_supply/AC/type", "Mains");

  let mut system = System::default();
  system.scan_power_supplies().unwrap();
  let mut supply = system
    .power_supplies
    .iter()
    .find(|supply| supply.name == "BAT0")
    .unwrap()
    .as_ref()
    .clone();
  let _managed = begin_managed_settings_iteration();
  supply.set_charge_threshold_end(0.6).unwrap();

  fixture.fail_read(&battery_type, ErrorKind::PermissionDenied);
  let error = system.scan_power_supplies().unwrap_err();
  assert!(error.to_string().contains("BAT0"));
  assert_eq!(system.power_supplies.len(), 1);
  let remaining_supply = system.power_supplies.iter().next().unwrap();
  assert_eq!(remaining_supply.name, "AC");
  assert_eq!(fs::applied_settings().len(), 1);

  fixture.clear_io(&battery_type);
  system.scan_power_supplies().unwrap();
  assert_eq!(system.power_supplies.len(), 2);

  fs::begin_settings_iteration();
  assert!(fs::restore_unmanaged_settings().is_empty());
  assert_eq!(stdfs::read_to_string(threshold).unwrap(), "80");
}

#[test]
fn shared_radeon_device_retains_ownership_after_one_card_disappears() {
  let fixture = SystemFixture::new();
  let device = fixture.path("/sys/devices/radeon");
  let method = device.join("power_method");
  fixture.write(&method, "profile");
  let drm = fixture.path("/sys/class/drm");
  link_shared_radeon_cards(&drm, &device);

  let mut system = System::default();
  system.scan_gpus().unwrap();
  assert_eq!(system.gpus.len(), 2);
  let _managed = begin_managed_settings_iteration();
  for gpu in &system.gpus {
    gpu.set_radeon_powersave("dynpm").unwrap();
  }
  assert_eq!(fs::applied_settings().len(), 1);

  stdfs::remove_dir_all(drm.join("card0")).unwrap();
  system.scan_gpus().unwrap();
  assert_eq!(system.gpus.len(), 1);
  assert_eq!(fs::applied_settings().len(), 1);

  fs::begin_settings_iteration();
  assert!(fs::restore_unmanaged_settings().is_empty());
  assert_eq!(stdfs::read_to_string(method).unwrap(), "profile");
}

#[test]
fn shutdown_restores_audio_and_platform_controls() {
  let fixture = SystemFixture::new();
  let timeout = fixture.path("/sys/module/snd_hda_intel/parameters/power_save");
  let reset =
    fixture.path("/sys/module/snd_hda_intel/parameters/power_save_controller");
  let profile = fixture.path("/sys/firmware/acpi/platform_profile");
  fixture.write(&timeout, "0");
  fixture.write(&reset, "N");
  fixture.write(&profile, "balanced");
  fixture.write(
    "/sys/firmware/acpi/platform_profile_choices",
    "balanced performance",
  );
  {
    let _managed = begin_managed_settings_iteration();
    audio::Delta {
      timeout_seconds:  Some(10.into()),
      reset_controller: Some(true.into()),
    }
    .apply()
    .unwrap();
    power_supply::PowerSupply::set_platform_profile("performance").unwrap();
    assert_eq!(stdfs::read_to_string(&timeout).unwrap(), "10");
    assert_eq!(stdfs::read_to_string(&reset).unwrap(), "Y");
    assert_eq!(stdfs::read_to_string(&profile).unwrap(), "performance");
  }
  assert_eq!(stdfs::read_to_string(timeout).unwrap(), "0");
  assert_eq!(stdfs::read_to_string(reset).unwrap(), "N");
  assert_eq!(stdfs::read_to_string(profile).unwrap(), "balanced");
  assert_eq!(fs::applied_settings(), Vec::<fs::AppliedSetting>::new());
}

#[test]
fn failed_rule_does_not_override_lower_priority_actions_and_recovers() {
  let fixture = SystemFixture::new();
  let policy = fixture.policy(0, &[0], "acpi-cpufreq");
  fixture.cpu_telemetry(&[0]);
  let system = fixture_cpu_system();
  let now = Instant::now();
  let eval = system.eval_state(
    now,
    now,
    PowerProfile::Balanced,
    false,
    &system.cpu_history(now),
  );
  let mut high: config::Rule = toml::from_str(
    "name='high'\npriority=2\ncpu.governor='performance'\naudio.\
     timeout-seconds='invalid'",
  )
  .unwrap();
  let low: config::Rule =
    toml::from_str("name='low'\npriority=1\ncpu.governor='powersave'").unwrap();
  let mut failures = RuntimeFailures::default();
  for expected in ["powersave", "performance"] {
    failures.begin_iteration();
    let (actions, applied) =
      evaluate_rules(&[low.clone(), high.clone()], &eval, &mut failures);
    assert_eq!(applied.contains(&high.name), expected == "performance");
    apply_actions(actions, &mut failures, &mut cpu::DmaLatency::default());
    failures.finish_iteration();
    assert_eq!(
      stdfs::read_to_string(policy.join("scaling_governor")).unwrap(),
      expected
    );
    assert_eq!(failures.errors.is_empty(), expected == "performance");
    high.audio = config::AudioDelta::default();
  }
}

#[test]
fn reload_keeps_active_rules_until_the_candidate_is_valid() {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("config.toml");
  let mut active = config::DaemonConfig::load_from(None).unwrap();
  let original = active.clone();
  for contents in [
    "invalid",
    "[[rule]]\nname='bad'\npriority=1\ncpu.frequency-mhz-minimum=-1\n",
    "[[rule]]\nname='bad'\npriority=1\nif='true'\n",
  ] {
    stdfs::write(&path, contents).unwrap();
    assert!(reload_config(&path, &mut active).is_err());
    assert_eq!(active, original);
  }
  stdfs::write(&path, "[[rule]]\nname='replacement'\npriority=1\n").unwrap();
  let serialized = reload_config(&path, &mut active).unwrap();
  assert_eq!(active.rules.len(), 1);
  assert_eq!(active.rules[0].name, "replacement");
  assert_eq!(
    toml::from_str::<config::DaemonConfig>(&serialized).unwrap(),
    active
  );
}

#[tokio::test]
async fn builtin_reload_succeeds_without_changing_the_config() {
  let mut active = config::DaemonConfig::load_from(None).unwrap();
  let original = active.clone();
  let state = RwLock::new(DaemonState::new("loaded".to_owned(), &[]));
  reload_daemon_config(None, &mut active, &state)
    .await
    .unwrap();
  assert_eq!(active, original);
  assert_eq!(state.read().await.config(), "loaded");
}

#[tokio::test]
async fn reload_restores_a_cpu_control_removed_from_the_rules() {
  let fixture = SystemFixture::new();
  let policy = fixture.policy(0, &[0], "acpi-cpufreq");
  fixture.cpu_telemetry(&[0]);
  let governor = policy.join("scaling_governor");
  let path = fixture.path("config.toml");
  let _managed = fs::manage_settings();
  let mut active = config::DaemonConfig::load_from(None).unwrap();
  let state = RwLock::new(DaemonState::new(String::new(), &[]));
  let mut polling = PollingState::new();
  let (applied_rules, _receiver) = watch::channel(Vec::new());

  for (action, expected) in [
    ("cpu.governor = 'performance'", "performance"),
    ("", "powersave"),
  ] {
    fixture.write(
      &path,
      format!("[[rule]]\nname='test'\npriority=1\n{action}\n"),
    );
    reload_daemon_config(Some(&path), &mut active, &state)
      .await
      .unwrap();
    polling.poll(&active, &state, &applied_rules).await;
    assert_eq!(state.read().await.rule_count(), 1);
    assert_eq!(stdfs::read_to_string(&governor).unwrap(), expected);
  }
  assert_eq!(fixture.write_count(&governor), 2);
  assert_eq!(fs::applied_settings(), Vec::<fs::AppliedSetting>::new());
}

#[tokio::test]
async fn cpu_hotplug_preserves_selection_and_restores_online_state() {
  let fixture = SystemFixture::new();
  let policy = fixture.policy(0, &[0, 1], "acpi-cpufreq");
  let sibling_online = "/sys/devices/system/cpu/cpu0/online";
  let online = "/sys/devices/system/cpu/cpu1/online";
  let latency = "/sys/devices/system/cpu/cpu1/power/pm_qos_resume_latency_us";
  fixture.write(sibling_online, "1");
  fixture.write(online, "1");
  fixture.write(latency, "0");
  fixture.cpu_telemetry(&[0, 1]);
  // Reject offlining until Watt has restored the selected CPU's latency.
  fixture.enforce_bounds(latency, online);

  let path = fixture.path("config.toml");
  let managed = fs::manage_settings();
  let mut active = config::DaemonConfig::load_from(None).unwrap();
  let state = RwLock::new(DaemonState::new(String::new(), &[]));
  let mut polling = PollingState::new();
  let (applied_rules, _receiver) = watch::channel(Vec::new());

  for (action, expected_online, expected_latency) in [
    ("cpu.pm-qos-resume-latency-us = 1", "1", "1"),
    ("cpu.online = false", "0", "0"),
    ("", "1", "0"),
    ("cpu.online = false", "0", "0"),
  ] {
    fixture.write(
      &path,
      format!(
        r#"
[[rule]]
name = "selected"
priority = 2
cpu.for = [1]
{action}

[[rule]]
name = "tune"
priority = 1
cpu.governor = "performance"
"#
      ),
    );
    reload_daemon_config(Some(&path), &mut active, &state)
      .await
      .unwrap();
    polling.poll(&active, &state, &applied_rules).await;
    assert_eq!(fs::read(online).unwrap().as_deref(), Some(expected_online));
    assert_eq!(
      fs::read(latency).unwrap().as_deref(),
      Some(expected_latency)
    );
    assert_eq!(
      fs::read(policy.join("scaling_governor"))
        .unwrap()
        .as_deref(),
      Some("performance")
    );

    if expected_online == "0" {
      fixture.cpu_telemetry(&[0]);
      polling.poll(&active, &state, &applied_rules).await;
      assert!(
        polling
          .system
          .cpus
          .iter()
          .any(|cpu| cpu.number == 1 && cpu.is_offline)
      );
      assert_eq!(fs::read(sibling_online).unwrap().as_deref(), Some("1"));
      assert!(
        !polling
          .runtime_failures
          .errors
          .keys()
          .any(|key| key.starts_with("CPU"))
      );
    } else {
      fixture.cpu_telemetry(&[0, 1]);
    }
  }

  drop(managed);
  assert_eq!(fs::read(online).unwrap().as_deref(), Some("1"));
  assert_eq!(fixture.write_count(online), 4);
}

#[tokio::test]
async fn cpu_hotplug_reports_a_kernel_rejection_and_can_retry() {
  let fixture = SystemFixture::new();
  fixture.policy(0, &[0, 1], "acpi-cpufreq");
  fixture.cpu_telemetry(&[0]);
  let online = "/sys/devices/system/cpu/cpu1/online";
  fixture.write(online, "0");
  fixture.write_result(online, Err(ErrorKind::PermissionDenied));

  let active = toml::from_str(
    r#"
[[rule]]
name = "bring-back"
priority = 1
cpu.for = [1]
cpu.online = true
"#,
  )
  .unwrap();
  let state = RwLock::new(DaemonState::new(String::new(), &[]));
  let (applied_rules, _receiver) = watch::channel(Vec::new());
  let managed = fs::manage_settings();
  let mut polling = PollingState::new();
  polling.poll(&active, &state, &applied_rules).await;
  let errors = &polling.runtime_failures.errors;
  assert!(
    errors.keys().any(|key| {
      key.starts_with("CPU hotplug") && key.contains("failed to write")
    }),
    "{errors:?}"
  );

  fixture.clear_io(online);
  polling.poll(&active, &state, &applied_rules).await;
  assert_eq!(fs::read(online).unwrap().as_deref(), Some("1"));
  assert!(
    !polling
      .runtime_failures
      .errors
      .keys()
      .any(|key| key.starts_with("CPU hotplug"))
  );

  drop(managed);
  assert_eq!(fs::read(online).unwrap().as_deref(), Some("0"));
}

#[cfg(feature = "metrics")]
#[test]
fn reload_rejects_metrics_listener_changes_without_replacing_rules() {
  let directory = tempfile::tempdir().unwrap();
  let path = directory.path().join("config.toml");
  let mut active = config::DaemonConfig::load_from(None).unwrap();
  let original = active.clone();
  stdfs::write(
    &path,
    r#"
[metrics]
listen-addr = "127.0.0.1"
port = 9999
[[rule]]
name = "replacement"
priority = 1
"#,
  )
  .unwrap();
  let error = reload_config(&path, &mut active).unwrap_err();
  assert!(error.to_string().contains("requires restarting"));
  assert_eq!(active, original);
}

#[test]
fn shared_policy_failure_does_not_repeat_or_skip_local_controls() {
  let fixture = SystemFixture::new();
  let policy = fixture.policy(0, &[0, 1], "intel_pstate");
  fixture.cpu_telemetry(&[0, 1]);
  let latency_paths = [0, 1].map(|number| {
    fixture.path(format!(
      "/sys/devices/system/cpu/cpu{number}/power/pm_qos_resume_latency_us"
    ))
  });
  for path in &latency_paths {
    fixture.write(path, "0");
  }

  let governor = policy.join("scaling_governor");
  fixture.write_result(&governor, Err(ErrorKind::PermissionDenied));
  let deltas = cpu::Cpu::all()
    .unwrap()
    .into_iter()
    .map(|cpu| {
      (Arc::new(cpu), cpu::Delta {
        governor: Some("performance".into()),
        pm_qos_resume_latency_us: Some("100".into()),
        ..cpu::Delta::default()
      })
    })
    .collect();
  let mut failures = RuntimeFailures::default();
  failures.apply_cpu_deltas(&deltas);
  assert_eq!(fixture.write_count(&governor), 1);
  assert_eq!(failures.errors.len(), 1);
  for path in latency_paths {
    assert_eq!(stdfs::read_to_string(path).unwrap(), "100");
  }

  fixture.clear_io(&governor);
  failures.begin_iteration();
  failures.apply_cpu_deltas(&deltas);
  failures.finish_iteration();
  assert!(failures.errors.is_empty());
  assert_eq!(fixture.write_count(&governor), 1);
  assert_eq!(stdfs::read_to_string(governor).unwrap(), "performance");
}

#[test]
fn missing_hardware_records_multiple_scan_failures() {
  let root = tempfile::tempdir().unwrap();
  let _root_guard = fs::set_system_root_for_tests(root.path());
  let mut system = System::default();
  let mut failures = RuntimeFailures::default();

  failures.begin_iteration();
  system.scan(&mut failures);

  assert!(failures.errors.len() > 1);
  assert!(system.cpu_log.is_empty());
}

#[test]
fn daemon_state_retains_recent_errors_in_latest_first_order() {
  let mut failures = RuntimeFailures::default();
  failures.begin_iteration();
  failures.record("first", &misstep::report!("one"));
  failures.record("second", &misstep::report!("two"));
  let mut state = DaemonState::new(String::new(), &[]);
  state.update_system(&System::default(), Vec::new(), None, &failures);
  assert_eq!(state.recent_errors().len(), 2);
  assert!(state.recent_errors()[0].contains("second"));
  assert!(state.recent_errors()[1].contains("first"));
}

#[test]
fn repeated_runtime_failures_are_counted_as_one_condition() {
  let mut failures = RuntimeFailures::default();

  failures.begin_iteration();
  failures.record("CPU 0 governor", &misstep::report!("rejected"));
  failures.record("CPU 0 governor", &misstep::report!("rejected"));

  assert_eq!(failures.errors.len(), 1);
  let failure = failures.errors.values().next().unwrap();
  assert_eq!(failure.occurrences, 2);
  let summary = failures.latest_message().unwrap();
  assert!(summary.contains("CPU 0 governor"));
  assert!(summary.contains("rejected"));
}

#[test]
fn rescans_reappearing_cpus_without_stale_capabilities() {
  let fixture = SystemFixture::new();
  let mut system = System::default();
  let mut failures = RuntimeFailures::default();

  fixture.policy(0, &[0], "acpi-cpufreq");
  fixture.cpu_telemetry(&[0]);
  failures.begin_iteration();
  system.scan(&mut failures);
  assert_eq!(system.cpus.len(), 1);

  stdfs::remove_dir_all(fixture.path("/sys/devices/system/cpu/cpu0")).unwrap();
  failures.begin_iteration();
  system.scan(&mut failures);
  assert!(system.cpus.is_empty());

  let policy = fixture.policy(0, &[0], "acpi-cpufreq");
  fixture.write(policy.join("scaling_governor"), "performance");
  failures.begin_iteration();
  system.scan(&mut failures);
  assert_eq!(system.cpus.len(), 1);
  let cpu = system.cpus.iter().next().unwrap();
  assert_eq!(cpu.governor.as_deref(), Some("performance"));
}

#[test]
fn policy_ownership_survives_one_member_but_not_policy_removal() {
  let fixture = SystemFixture::new();
  let policy = fixture.policy(0, &[0, 1], "intel_pstate");
  fixture.cpu_telemetry(&[0, 1]);
  let _settings = begin_managed_settings_iteration();
  let mut system = System::default();
  let apply_governor = |system: &mut System| {
    system.scan_cpus().unwrap();
    let cpu = system.cpus.iter().next().unwrap();
    let mut cpu = cpu.as_ref().clone();
    cpu.set_governor("performance").unwrap();
  };
  apply_governor(&mut system);

  stdfs::remove_dir_all(fixture.path("/sys/devices/system/cpu/cpu0")).unwrap();
  system.scan_cpus().unwrap();
  assert_eq!(fs::applied_settings().len(), 1);

  stdfs::remove_dir_all(fixture.path("/sys/devices/system/cpu/cpu1")).unwrap();
  system.scan_cpus().unwrap();
  assert_eq!(fs::applied_settings(), Vec::<fs::AppliedSetting>::new());

  fixture.policy(0, &[0], "intel_pstate");
  let governor = policy.join("scaling_governor");
  fixture.write(&governor, "schedutil");
  apply_governor(&mut system);

  fs::begin_settings_iteration();
  assert!(fs::restore_unmanaged_settings().is_empty());
  assert_eq!(stdfs::read_to_string(governor).unwrap(), "schedutil");
}

#[test]
fn partial_cpu_scan_preserves_original_settings_for_restoration() {
  let fixture = SystemFixture::new();
  let policy = fixture.policy(0, &[0], "acpi-cpufreq");
  fixture.policy(1, &[1], "acpi-cpufreq");
  fixture.cpu_telemetry(&[0, 1]);
  let governor = policy.join("scaling_governor");
  fixture.write(&governor, "powersave");
  let latency = "/sys/devices/system/cpu/cpu0/power/pm_qos_resume_latency_us";
  fixture.write(latency, "0");

  let _settings = begin_managed_settings_iteration();
  let mut system = System::default();
  system.scan_cpus().unwrap();
  fs::write(&governor, "performance").unwrap();
  fs::observe(&governor, "performance");
  fs::write(latency, "100").unwrap();
  fs::observe(latency, "100");

  let mut state = DaemonState::new(String::new(), &[]);
  let mut failures = RuntimeFailures::default();
  let mut publish_cpu_scan = |system: &mut System, state: &mut DaemonState| {
    failures.begin_iteration();
    system.scan_component(&mut failures, "CPU scan", System::scan_cpus);
    failures.finish_iteration();
    state.update_system(system, Vec::new(), None, &failures);
  };

  fixture.fail_read(&governor, ErrorKind::PermissionDenied);
  publish_cpu_scan(&mut system, &mut state);
  assert_eq!(state.error_count(), 1);
  assert!(state.latest_error().unwrap().contains("cpu0"));
  assert_eq!(system.cpus.len(), 1);

  fixture.clear_io(&governor);
  publish_cpu_scan(&mut system, &mut state);
  assert_eq!(state.error_count(), 0);
  assert_eq!(state.cpu_count(), 2);

  fs::begin_settings_iteration();
  assert!(fs::restore_unmanaged_settings().is_empty());
  assert_eq!(stdfs::read_to_string(governor).unwrap(), "powersave");
  assert_eq!(fs::read(latency).unwrap().as_deref(), Some("0"));
}

#[test]
fn status_lists_shared_policies_once() {
  let fixture = SystemFixture::new();
  fixture.policy(0, &[0, 1], "intel_pstate");
  fixture.policy(2, &[2], "acpi-cpufreq");
  fixture.cpu_telemetry(&[0, 1, 2]);

  let mut state = DaemonState::new(String::new(), &[]);
  state.system.scan_cpus().unwrap();
  let policies = state.cpu_policies();
  assert_eq!(policies.len(), 2);
  assert_eq!(policies[0].name, "policy0");
  assert_eq!(policies[0].related_cpus, [0, 1]);
  assert_eq!(policies[1].name, "policy2");
  assert_eq!(policies[1].related_cpus, [2]);
}

#[test]
fn capabilities_include_per_cpu_controls_without_cpufreq() {
  let fixture = SystemFixture::new();
  let policy = fixture.policy(0, &[0, 1], "acpi-cpufreq");
  fixture.cpu_telemetry(&[0, 1, 2]);
  fixture.write(
    policy.join("scaling_available_governors"),
    "powersave performance",
  );
  fixture.write("/sys/devices/system/cpu/cpu2/power/energy_perf_bias", "6");
  fixture.write(
    policy.join("energy_performance_preference"),
    "balance_power",
  );
  fixture.write(
    policy.join("energy_performance_available_preferences"),
    "performance balance_power power",
  );

  let mut state = DaemonState::new(String::new(), &[]);
  state.system.scan_cpus().unwrap();
  let cpus = state.cpu_capabilities();
  let cpu_numbers: Vec<_> = cpus.iter().map(|cpu| cpu.number).collect();
  assert_eq!(cpu_numbers, [0, 1, 2]);
  assert_eq!(cpus[0].policy, cpus[1].policy);
  assert_eq!(cpus[0].governors, ["powersave", "performance"]);
  assert_eq!(cpus[0].governors, cpus[1].governors);
  assert_eq!(cpus[0].epps, ["performance", "balance_power", "power"]);
  assert_eq!(cpus[0].epps, cpus[1].epps);

  assert!(cpus[2].policy.is_none());
  assert!(!cpus[2].frequency_control);
  assert_eq!(cpus[2].governors, Vec::<String>::new());
  assert_ne!(cpus[2].epbs, Vec::<String>::new());
}

#[test]
fn single_charge_threshold_is_set_and_restored() {
  let fixture = SystemFixture::new();
  let end_battery = fixture.path("/sys/class/power_supply/BAT0");
  let start_battery = fixture.path("/sys/class/power_supply/BAT1");
  fixture.write(end_battery.join("type"), "Battery");
  fixture.write(start_battery.join("type"), "Battery");
  let end = end_battery.join("charge_control_end_threshold");
  let start = start_battery.join("charge_control_start_threshold");
  fixture.write(&end, "80");
  fixture.write(&start, "40");

  let mut system = System::default();
  system.scan_power_supplies().unwrap();
  let mut end_supply = system
    .power_supplies
    .iter()
    .find(|s| s.name == "BAT0")
    .unwrap()
    .as_ref()
    .clone();
  let mut start_supply = system
    .power_supplies
    .iter()
    .find(|s| s.name == "BAT1")
    .unwrap()
    .as_ref()
    .clone();
  assert_eq!(end_supply.charge_threshold_path_end(), Some(end.clone()));
  assert!(end_supply.charge_threshold_path_start().is_none());
  assert_eq!(
    start_supply.charge_threshold_path_start(),
    Some(start.clone())
  );
  assert!(start_supply.charge_threshold_path_end().is_none());
  assert_eq!(end_supply.charge_threshold_end, 0.8);
  assert_eq!(start_supply.charge_threshold_start, 0.4);

  let _managed = begin_managed_settings_iteration();
  power_supply::Delta {
    charge_threshold_start: None,
    charge_threshold_end:   Some(0.6.into()),
  }
  .apply(&mut end_supply)
  .unwrap();
  power_supply::Delta {
    charge_threshold_start: Some(0.3.into()),
    charge_threshold_end:   None,
  }
  .apply(&mut start_supply)
  .unwrap();
  assert_eq!(stdfs::read_to_string(&end).unwrap(), "60");
  assert_eq!(stdfs::read_to_string(&start).unwrap(), "30");
  assert!(end_supply.set_charge_threshold_start(0.4).is_err());
  assert!(!end_battery.join("charge_control_start_threshold").exists());
  assert!(start_supply.set_charge_threshold_end(0.8).is_err());
  assert!(!start_battery.join("charge_control_end_threshold").exists());

  fs::begin_settings_iteration();
  assert!(fs::restore_unmanaged_settings().is_empty());
  assert_eq!(stdfs::read_to_string(end).unwrap(), "80");
  assert_eq!(stdfs::read_to_string(start).unwrap(), "40");
}
