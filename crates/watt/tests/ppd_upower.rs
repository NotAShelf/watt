//! The power-profiles-daemon API under org.freedesktop.UPower.PowerProfiles,
//! the name KDE Plasma 6 and powerprofilesctl 0.30 use, alongside
//! net.hadess.PowerProfiles.

mod support;

use std::time::{
  Duration,
  Instant,
};

use dbus::{
  arg::{
    PropMap,
    prop_cast,
  },
  message::MatchRule,
};
use futures_util::StreamExt as _;
use support::{
  Connection,
  Dictionary,
  EPP,
  GOVERNOR,
  Harness,
  ServiceProxy,
  bounded,
  ppd,
  string,
  upower,
};

const UPOWER_PATH: &str = "/org/freedesktop/UPower/PowerProfiles";
const UPOWER_INTERFACE: &str = "org.freedesktop.UPower.PowerProfiles";

const PROFILE_RULES: &str = r#"
[[rule]]
name     = "performance"
priority = 20
if       = { is-equal = "performance", value = "$power-profile-preference" }
cpu.governor = "performance"

[[rule]]
name     = "power-saver"
priority = 21
if       = { is-equal = "power-saver", value = "$power-profile-preference" }
cpu.governor = "powersave"

[[rule]]
name     = "baseline"
priority = 0
cpu.governor = "schedutil"
"#;

async fn active_profile(proxy: &ServiceProxy) -> String {
  bounded(proxy.get_property::<String>("ActiveProfile"))
    .await
    .unwrap()
}

async fn set_profile(proxy: &ServiceProxy, profile: &str) {
  bounded(proxy.set_property("ActiveProfile", profile))
    .await
    .unwrap();
}

/// PropertiesChanged signals from the UPower object.
async fn upower_changes(
  connection: &Connection,
) -> (
  dbus::nonblock::MsgMatch,
  impl futures_util::Stream<Item = dbus::Message>,
) {
  let mut rule = MatchRule::new_signal(
    "org.freedesktop.DBus.Properties",
    "PropertiesChanged",
  );
  rule.path = Some(UPOWER_PATH.into());
  connection
    .inner()
    .add_match(rule)
    .await
    .unwrap()
    .msg_stream()
}

/// Wait for a PropertiesChanged from the UPower object whose changed values
/// set `property` to `value`. The value has to be among the changed values:
/// KDE's powerdevil ignores the invalidated list.
async fn wait_for_change(
  changes: &mut (impl futures_util::Stream<Item = dbus::Message> + Unpin),
  property: &str,
  value: &str,
) {
  loop {
    let message = bounded(changes.next()).await.unwrap();
    let (interface, changed, _): (String, PropMap, Vec<String>) =
      message.read3().unwrap();
    assert_eq!(interface, UPOWER_INTERFACE);
    if prop_cast::<String>(&changed, property).map(String::as_str)
      == Some(value)
    {
      return;
    }
  }
}

#[tokio::test]
async fn upower_name_serves_the_same_profile_state() {
  let mut daemon = Harness::start(PROFILE_RULES).await;
  let connection = daemon.connection();
  let hadess = ppd(&connection).await;
  let upower = upower(&connection).await;

  let version: String = bounded(upower.get_property("Version")).await.unwrap();
  assert_eq!(version, env!("CARGO_PKG_VERSION"));

  // power-profiles-daemon's order, lowest power first.
  let profiles: Vec<Dictionary> =
    bounded(upower.get_property("Profiles")).await.unwrap();
  let names: Vec<&str> = profiles
    .iter()
    .map(|profile| string(profile, "Profile"))
    .collect();
  assert_eq!(names, ["power-saver", "balanced", "performance"]);

  assert_eq!(active_profile(&upower).await, "balanced");
  daemon.wait_file(GOVERNOR, "schedutil").await;

  // A change through either name is visible on the other, and UPower clients
  // hear about a change made through net.hadess.
  let (_guard, mut changes) = upower_changes(&connection).await;
  set_profile(&hadess, "performance").await;
  assert_eq!(active_profile(&upower).await, "performance");
  wait_for_change(&mut changes, "ActiveProfile", "performance").await;
  daemon.wait_file(GOVERNOR, "performance").await;

  set_profile(&upower, "power-saver").await;
  assert_eq!(active_profile(&hadess).await, "power-saver");
  daemon.wait_file(GOVERNOR, "powersave").await;

  set_profile(&upower, "balanced").await;
  daemon.wait_file(GOVERNOR, "schedutil").await;

  // Holds work through the UPower name too.
  let cookie: u32 =
    bounded(upower.invoke_result(
      "HoldProfile",
      ("performance", "test", "watt-upower-test"),
    ))
    .await
    .unwrap();
  assert_eq!(active_profile(&hadess).await, "performance");
  wait_for_change(&mut changes, "PerformanceInhibited", "test").await;
  bounded(upower.invoke("ReleaseProfile", (cookie,)))
    .await
    .unwrap();
  assert_eq!(active_profile(&hadess).await, "balanced");
  wait_for_change(&mut changes, "ActiveProfile", "balanced").await;

  daemon.shutdown("-TERM").await;
}

#[tokio::test]
async fn builtin_rules_follow_the_chosen_profile() {
  let mut daemon =
    Harness::start(include_str!("../../config/src/config.toml")).await;
  let connection = daemon.connection();
  let upower = upower(&connection).await;

  daemon.wait_file(EPP, "balance_performance").await;
  // Each change applies at once, not at the next poll (5 s apart here).
  for (profile, epp) in [
    ("performance", "performance"),
    ("power-saver", "power"),
    ("balanced", "balance_performance"),
  ] {
    let started = Instant::now();
    set_profile(&upower, profile).await;
    daemon.wait_file(EPP, epp).await;
    assert!(
      started.elapsed() < Duration::from_secs(2),
      "{profile} took {:?}",
      started.elapsed(),
    );
  }

  daemon.shutdown("-TERM").await;
}
