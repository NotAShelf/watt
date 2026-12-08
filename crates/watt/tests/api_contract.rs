#![cfg(test)]

mod support;

use std::sync::{
  Arc,
  atomic::Ordering,
};

use dbus::{
  arg::ArgType,
  nonblock::Proxy,
};
use futures_util::StreamExt as _;
use support::{
  Connection,
  Dictionary,
  GOVERNOR,
  Harness,
  ServiceProxy,
  assert_denied,
  bounded,
  call,
  native,
  ppd,
  reload,
  reloaded,
  rule,
  string,
  value,
};

fn attribute<'a>(xml: &'a str, name: &str) -> &'a str {
  xml
    .split_once(&format!("{name}=\""))
    .unwrap()
    .1
    .split('"')
    .next()
    .unwrap()
}

fn interface<'a>(xml: &'a str, name: &str) -> &'a str {
  xml
    .split_once(&format!("<interface name=\"{name}\">"))
    .unwrap_or_else(|| panic!("missing interface {name}: {xml}"))
    .1
    .split("</interface>")
    .next()
    .unwrap()
}

fn member<'a>(xml: &'a str, kind: &str, name: &str) -> &'a str {
  let start = xml
    .find(&format!("<{kind} name=\"{name}\""))
    .unwrap_or_else(|| panic!("missing {kind} {name}: {xml}"));
  let xml = &xml[start..];
  let header_end = xml.find('>').unwrap() + 1;
  if xml[..header_end].ends_with("/>") {
    return &xml[..header_end];
  }
  let end = xml.find(&format!("</{kind}>")).unwrap();
  &xml[..end]
}

fn assert_signature(
  xml: &str,
  kind: &str,
  name: &str,
  input: &str,
  output: &str,
) {
  let member = member(xml, kind, name);
  let arguments: Vec<_> = member.split("<arg ").skip(1).collect();
  let inputs: String = arguments
    .iter()
    .filter(|arg| arg.contains("direction=\"in\""))
    .map(|arg| attribute(arg, "type"))
    .collect();
  let outputs: String = arguments
    .iter()
    .filter(|arg| !arg.contains("direction=\"in\""))
    .map(|arg| attribute(arg, "type"))
    .collect();
  assert_eq!(inputs, input, "{kind} {name} input changed");
  assert_eq!(outputs, output, "{kind} {name} output changed");
}

fn assert_property(xml: &str, name: &str, signature: &str, access: &str) {
  let property = member(xml, "property", name);
  assert_eq!(attribute(property, "type"), signature, "property {name}");
  assert_eq!(attribute(property, "access"), access, "property {name}");
}

async fn introspect(
  connection: &Connection,
  destination: &str,
  path: &str,
) -> String {
  let proxy = Proxy::new(
    destination,
    path,
    support::DEADLINE,
    Arc::clone(connection.inner()),
  );
  let (xml,): (String,) = bounded(proxy.method_call(
    "org.freedesktop.DBus.Introspectable",
    "Introspect",
    (),
  ))
  .await
  .unwrap();
  xml
}

#[tokio::test]
async fn existing_dbus_endpoints_keep_their_signatures() {
  let mut daemon = Harness::start("rule = []\n").await;
  let connection = daemon.connection();
  let xml =
    introspect(&connection, "dev.notashelf.Watt", "/dev/notashelf/Watt").await;
  let watt = interface(&xml, "dev.notashelf.Watt");
  for (name, input, output) in [
    ("Reload", "", ""),
    ("VerifyConfiguration", "sb", "a(ssqss)"),
    ("GetStatus", "", "a{sv}"),
    ("GetCpuPolicies", "", "a(ssaus)"),
    ("GetAppliedRules", "", "as"),
    ("GetRules", "", "a(sq)"),
    ("GetCpuCapabilities", "", "aa{sv}"),
    ("GetBoostCapabilities", "", "a{sv}"),
    ("GetRecentErrors", "", "as"),
    ("GetAppliedSettings", "", "a(ssss)"),
    ("GetConfig", "", "s"),
    ("GetAppliedSettingDetails", "", "aa{sv}"),
    ("GetPollingDiagnostics", "", "a{sv}"),
    ("GetDeviceCapabilities", "", "aa{sv}"),
  ] {
    assert_signature(watt, "method", name, input, output);
  }
  for (name, signature) in [
    ("Version", "s"),
    ("RuleCount", "u"),
    ("CpuCount", "u"),
    ("PerformanceDegraded", "s"),
    ("ErrorCount", "u"),
    ("DegradedConditions", "aa{sv}"),
    ("LatestError", "s"),
    ("InterfaceVersion", "u"),
  ] {
    assert_property(watt, name, signature, "read");
  }
  for (name, signature) in [
    ("AppliedRulesChanged", ""),
    ("AppliedSettingsChanged", ""),
    ("ConfigurationReloaded", "bs"),
    ("CapabilitiesChanged", ""),
  ] {
    assert_signature(watt, "signal", name, "", signature);
  }
  let proxy = native(&connection);
  assert_eq!(
    bounded(proxy.get_property::<u32>("InterfaceVersion"))
      .await
      .unwrap(),
    1
  );
  let diagnostics: Dictionary = call(&proxy, "GetPollingDiagnostics").await;
  for (key, kind) in [
    ("clamped-delay-seconds", ArgType::Double),
    ("evaluation-elapsed-seconds", ArgType::Double),
    ("cpu-sample-count", ArgType::UInt64),
  ] {
    assert_eq!(diagnostics[key].0.arg_type(), kind, "{key}");
  }

  let xml = introspect(
    &connection,
    "net.hadess.PowerProfiles",
    "/net/hadess/PowerProfiles",
  )
  .await;
  let ppd = interface(&xml, "net.hadess.PowerProfiles");
  assert_property(ppd, "ActiveProfile", "s", "readwrite");
  assert_property(ppd, "Profiles", "aa{sv}", "read");
  assert_signature(ppd, "method", "HoldProfile", "sss", "u");
  assert_signature(ppd, "method", "ReleaseProfile", "u", "");
  assert_signature(ppd, "signal", "ProfileReleased", "", "u");
  daemon.shutdown("-TERM").await;
}

async fn profile(native: &ServiceProxy) -> String {
  let status: Dictionary = call(native, "GetStatus").await;
  string(&status, "profile").to_owned()
}

#[tokio::test]
async fn denied_mutations_leave_live_state_unchanged() {
  let mut daemon =
    Harness::start(&rule("initial", "cpu.governor = 'performance'")).await;
  let connection = daemon.connection();
  let native = native(&connection);
  let ppd = ppd(&connection);
  let hold = ("power-saver", "test", "watt-process-test");
  daemon.wait_file(GOVERNOR, "performance").await;
  let before: String = call(&native, "GetConfig").await;
  daemon.config(&rule("replacement", "cpu.governor = 'schedutil'"));

  daemon.allowed.store(false, Ordering::SeqCst);
  assert_denied(&bounded(native.invoke("Reload", ())).await.unwrap_err());
  assert_eq!(call::<String>(&native, "GetConfig").await, before);
  assert_eq!(daemon.read(GOVERNOR), "performance");
  assert_denied(
    &bounded(ppd.set_property("ActiveProfile", "performance"))
      .await
      .unwrap_err(),
  );
  assert_eq!(profile(&native).await, "balanced");
  assert_denied(
    &bounded(ppd.invoke_result::<_, u32>("HoldProfile", hold))
      .await
      .unwrap_err(),
  );

  daemon.allowed.store(true, Ordering::SeqCst);
  reload(&native).await;
  daemon.wait_file(GOVERNOR, "schedutil").await;
  bounded(ppd.set_property("ActiveProfile", "performance"))
    .await
    .unwrap();
  assert_eq!(profile(&native).await, "performance");
  let cookie: u32 = bounded(ppd.invoke_result("HoldProfile", hold))
    .await
    .unwrap();
  assert_eq!(profile(&native).await, "power-saver");

  let other = Connection::address(&daemon.address).unwrap();
  let other = support::ppd(&other);
  daemon.allowed.store(false, Ordering::SeqCst);
  assert_denied(
    &bounded(other.invoke("ReleaseProfile", (cookie,)))
      .await
      .unwrap_err(),
  );
  assert_eq!(profile(&native).await, "power-saver");
  let actions_before_release = daemon.actions.load(Ordering::SeqCst);
  bounded(ppd.invoke("ReleaseProfile", (cookie,)))
    .await
    .unwrap();
  assert_eq!(
    daemon.actions.load(Ordering::SeqCst),
    actions_before_release,
    "the hold owner must be able to release it without consulting polkit"
  );
  assert_eq!(profile(&native).await, "performance");

  daemon.allowed.store(true, Ordering::SeqCst);
  let cookie: u32 = bounded(ppd.invoke_result("HoldProfile", hold))
    .await
    .unwrap();
  assert_eq!(profile(&native).await, "power-saver");
  let actions_before_release = daemon.actions.load(Ordering::SeqCst);
  bounded(other.invoke("ReleaseProfile", (cookie,)))
    .await
    .unwrap();
  assert_eq!(
    daemon.actions.load(Ordering::SeqCst),
    actions_before_release + 1,
    "releasing someone else's hold must consult polkit"
  );
  assert_eq!(profile(&native).await, "performance");
  daemon.shutdown("-TERM").await;
}

#[tokio::test]
async fn applied_settings_keep_legacy_output_and_expose_rule_details() {
  let mut daemon =
    Harness::start(&rule("attributed", "cpu.governor = 'performance'")).await;
  let connection = daemon.connection();
  let proxy = native(&connection);
  daemon.wait_file(GOVERNOR, "performance").await;
  let path = daemon.path(GOVERNOR).display().to_string();
  let legacy: Vec<(String, String, String, String)> =
    call(&proxy, "GetAppliedSettings").await;
  assert_eq!(legacy, [(
    path.clone(),
    "performance".to_owned(),
    "performance".to_owned(),
    "verified".to_owned()
  )]);
  let details: Vec<Dictionary> = call(&proxy, "GetAppliedSettingDetails").await;
  let [detail] = details.as_slice() else {
    panic!("expected one setting: {details:?}");
  };
  assert_eq!(string(detail, "path"), path);
  assert_eq!(string(detail, "requested"), "performance");
  assert_eq!(string(detail, "observed"), "performance");
  assert_eq!(string(detail, "verification"), "verified");
  assert_eq!(string(detail, "rule"), "attributed");
  assert_eq!(value::<u16>(detail, "priority"), 10);

  let capabilities: Vec<Dictionary> = call(&proxy, "GetCpuCapabilities").await;
  let [cpu] = capabilities.as_slice() else {
    panic!("expected one CPU: {capabilities:?}");
  };
  assert_eq!(value::<u64>(cpu, "min-khz"), 800_000);
  assert_eq!(value::<u64>(cpu, "max-khz"), 3_000_000);
  daemon.shutdown("-TERM").await;
}

#[tokio::test]
async fn native_signals_announce_reload_rule_setting_and_capability_changes() {
  let mut daemon =
    Harness::start(&rule("initial", "cpu.governor = 'performance'")).await;
  let connection = daemon.connection();
  let proxy = native(&connection);
  daemon.wait_file(GOVERNOR, "performance").await;
  let mut reloads =
    proxy.receive_signal("ConfigurationReloaded").await.unwrap();
  let mut rules = proxy.receive_signal("AppliedRulesChanged").await.unwrap();
  let mut settings = proxy
    .receive_signal("AppliedSettingsChanged")
    .await
    .unwrap();
  let mut capabilities =
    proxy.receive_signal("CapabilitiesChanged").await.unwrap();

  daemon.config(&rule("updated", "cpu.governor = 'schedutil'"));
  reload(&proxy).await;
  let (success, message) = reloaded(&mut reloads).await;
  assert!(success, "{message}");
  bounded(rules.next()).await.unwrap();
  bounded(settings.next()).await.unwrap();
  daemon.wait_file(GOVERNOR, "schedutil").await;
  assert_eq!(call::<Vec<String>>(&proxy, "GetAppliedRules").await, [
    "updated"
  ]);

  daemon.policy(1);
  daemon.telemetry(&[0, 1]);
  daemon.signal("-HUP");
  let (success, message) = reloaded(&mut reloads).await;
  assert!(success, "{message}");
  bounded(capabilities.next()).await.unwrap();
  let devices: Vec<Dictionary> = call(&proxy, "GetDeviceCapabilities").await;
  let root = daemon.path("/sys/devices/system/cpu/cpufreq");
  let policies: Vec<_> = devices
    .iter()
    .filter(|device| string(device, "subsystem") == "cpu-policy")
    .collect();
  assert_eq!(policies.len(), 2);
  for policy in policies {
    let path = string(policy, "path");
    assert!(
      path.starts_with(root.to_str().unwrap()),
      "capability escaped private root: {path}"
    );
    let controls: Vec<String> = value(policy, "controls");
    for control in ["governor", "epp", "frequency-minimum", "frequency-maximum"]
    {
      assert!(controls.iter().any(|name| name == control), "{controls:?}");
    }
  }
  assert_eq!(
    call::<Vec<Dictionary>>(&proxy, "GetCpuCapabilities")
      .await
      .len(),
    2
  );
  daemon.shutdown("-TERM").await;
}
