//! KDE Plasma 6 and `powerprofilesctl` 0.30 use the `UPower` name, while
//! older clients use `net.hadess.PowerProfiles`.

#![cfg(test)]

mod support;

use std::time::Duration;

use futures_util::StreamExt as _;
use support::{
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

async fn active_profile(proxy: &ServiceProxy) -> String {
  bounded(proxy.get_property("ActiveProfile")).await.unwrap()
}

#[tokio::test]
async fn upower_name_serves_the_same_profile_state() {
  let mut daemon = Harness::start(
    r#"
[[rule]]
name = "performance"
priority = 20
if = { is-equal = "performance", value = "$power-profile-preference" }
cpu.governor = "performance"

[[rule]]
name = "power-saver"
priority = 21
if = { is-equal = "power-saver", value = "$power-profile-preference" }
cpu.governor = "powersave"

[[rule]]
name = "baseline"
priority = 0
cpu.governor = "schedutil"
"#,
  )
  .await;
  let connection = daemon.connection();
  let hadess = ppd(&connection);
  let upower = upower(&connection);

  for proxy in [&hadess, &upower] {
    let version: String = bounded(proxy.get_property("Version")).await.unwrap();
    assert_eq!(version, env!("CARGO_PKG_VERSION"));
    let profiles: Vec<Dictionary> =
      bounded(proxy.get_property("Profiles")).await.unwrap();
    let names: Vec<&str> = profiles
      .iter()
      .map(|profile| string(profile, "Profile"))
      .collect();
    assert_eq!(names, ["power-saver", "balanced", "performance"]);
  }

  assert_eq!(active_profile(&upower).await, "balanced");
  daemon.wait_file(GOVERNOR, "schedutil").await;
  let mut hadess_changes = hadess.property_changes().await;
  let mut upower_changes = upower.property_changes().await;
  for (writer, reader, profile, governor) in [
    (&hadess, &upower, "performance", "performance"),
    (&upower, &hadess, "power-saver", "powersave"),
    (&upower, &hadess, "balanced", "schedutil"),
  ] {
    bounded(writer.set_property("ActiveProfile", profile))
      .await
      .unwrap();
    assert_eq!(active_profile(reader).await, profile);
    hadess
      .assert_profile_change(&mut hadess_changes, profile, "", 0)
      .await;
    upower
      .assert_profile_change(&mut upower_changes, profile, "", 0)
      .await;
    daemon.wait_file(GOVERNOR, governor).await;
  }

  let cookie: u32 =
    bounded(upower.invoke_result(
      "HoldProfile",
      ("performance", "test", "watt-upower-test"),
    ))
    .await
    .unwrap();
  assert_eq!(active_profile(&hadess).await, "performance");
  upower
    .assert_profile_change(&mut upower_changes, "performance", "test", 1)
    .await;
  hadess
    .assert_profile_change(&mut hadess_changes, "performance", "test", 1)
    .await;

  let mut hadess_released =
    hadess.receive_signal("ProfileReleased").await.unwrap();
  let mut upower_released =
    upower.receive_signal("ProfileReleased").await.unwrap();
  bounded(upower.invoke("ReleaseProfile", (cookie,)))
    .await
    .unwrap();
  assert_eq!(active_profile(&hadess).await, "balanced");
  upower
    .assert_profile_change(&mut upower_changes, "balanced", "", 0)
    .await;
  hadess
    .assert_profile_change(&mut hadess_changes, "balanced", "", 0)
    .await;
  for released in [&mut hadess_released, &mut upower_released] {
    let message = bounded(released.next()).await.unwrap();
    assert_eq!(message.read1::<u32>().unwrap(), cookie);
  }

  daemon.shutdown("-TERM").await;
}

#[tokio::test]
async fn builtin_rules_follow_the_chosen_profile() {
  let mut daemon =
    Harness::start(include_str!("../../config/src/config.toml")).await;
  let connection = daemon.connection();
  let upower = upower(&connection);
  daemon.wait_file(EPP, "balance_performance").await;

  // The normal poll interval is five seconds.
  for (profile, epp) in [
    ("performance", "performance"),
    ("power-saver", "power"),
    ("balanced", "balance_performance"),
  ] {
    tokio::time::timeout(Duration::from_secs(2), async {
      upower.set_property("ActiveProfile", profile).await.unwrap();
      daemon.wait_file(EPP, epp).await;
    })
    .await
    .unwrap_or_else(|_| panic!("{profile} did not apply within two seconds"));
  }
  daemon.shutdown("-TERM").await;
}
