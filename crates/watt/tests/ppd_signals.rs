//! Desktop clients such as KDE's powerdevil only read the changed values
//! in `PropertiesChanged`, not the list of invalidated properties.

#![cfg(test)]

mod support;

use support::{
  Harness,
  bounded,
  ppd,
  rule,
};

#[tokio::test]
async fn profile_changes_signal_their_values() {
  let mut daemon =
    Harness::start(&rule("baseline", "cpu.governor = 'schedutil'")).await;
  let connection = daemon.connection();
  let ppd = ppd(&connection);
  let mut changes = ppd.property_changes().await;

  for profile in ["performance", "balanced"] {
    bounded(ppd.set_property("ActiveProfile", profile))
      .await
      .unwrap();
    ppd
      .assert_profile_change(&mut changes, profile, "", 0)
      .await;
  }

  let cookie: u32 = bounded(
    ppd.invoke_result("HoldProfile", ("performance", "test", "watt-test")),
  )
  .await
  .unwrap();
  ppd
    .assert_profile_change(&mut changes, "performance", "test", 1)
    .await;

  bounded(ppd.invoke("ReleaseProfile", (cookie,)))
    .await
    .unwrap();
  ppd
    .assert_profile_change(&mut changes, "balanced", "", 0)
    .await;

  daemon.shutdown("-TERM").await;
}
