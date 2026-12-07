//! PropertiesChanged on the power-profiles-daemon interface carries the new
//! values, as power-profiles-daemon sends them. KDE's powerdevil reads only
//! the changed values and ignores the invalidated list, so a bare
//! invalidation never reaches the desktop.

mod support;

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
  Harness,
  bounded,
  ppd,
  rule,
};

const PATH: &str = "/net/hadess/PowerProfiles";
const INTERFACE: &str = "net.hadess.PowerProfiles";

/// PropertiesChanged signals from the power-profiles-daemon object.
async fn changes(
  connection: &Connection,
) -> (
  dbus::nonblock::MsgMatch,
  impl futures_util::Stream<Item = dbus::Message>,
) {
  let mut rule = MatchRule::new_signal(
    "org.freedesktop.DBus.Properties",
    "PropertiesChanged",
  );
  rule.path = Some(PATH.into());
  connection
    .inner()
    .add_match(rule)
    .await
    .unwrap()
    .msg_stream()
}

/// The next PropertiesChanged whose changed values set `property` to
/// `value`. Returns the whole changed dictionary.
async fn wait_for_change(
  changes: &mut (impl futures_util::Stream<Item = dbus::Message> + Unpin),
  property: &str,
  value: &str,
) -> PropMap {
  loop {
    let message = bounded(changes.next()).await.unwrap();
    let (interface, changed, _): (String, PropMap, Vec<String>) =
      message.read3().unwrap();
    assert_eq!(interface, INTERFACE);
    if prop_cast::<String>(&changed, property).map(String::as_str)
      == Some(value)
    {
      return changed;
    }
  }
}

#[tokio::test]
async fn profile_changes_signal_their_values() {
  let mut daemon =
    Harness::start(&rule("baseline", "cpu.governor = 'schedutil'")).await;
  let connection = daemon.connection();
  let ppd = ppd(&connection).await;
  let (_guard, mut changes) = changes(&connection).await;

  bounded(ppd.set_property("ActiveProfile", "performance"))
    .await
    .unwrap();
  let changed =
    wait_for_change(&mut changes, "ActiveProfile", "performance").await;
  // The hold properties travel with it, so a client never has to re-read.
  assert_eq!(
    prop_cast::<String>(&changed, "PerformanceInhibited").map(String::as_str),
    Some(""),
  );
  assert!(changed.contains_key("ActiveProfileHolds"), "{changed:?}");

  bounded(ppd.set_property("ActiveProfile", "balanced"))
    .await
    .unwrap();
  wait_for_change(&mut changes, "ActiveProfile", "balanced").await;

  let cookie: u32 = bounded(
    ppd.invoke_result("HoldProfile", ("performance", "test", "watt-test")),
  )
  .await
  .unwrap();
  let changed =
    wait_for_change(&mut changes, "PerformanceInhibited", "test").await;
  assert_eq!(
    prop_cast::<String>(&changed, "ActiveProfile").map(String::as_str),
    Some("performance"),
  );

  bounded(ppd.invoke("ReleaseProfile", (cookie,)))
    .await
    .unwrap();
  wait_for_change(&mut changes, "ActiveProfile", "balanced").await;

  daemon.shutdown("-TERM").await;
}
