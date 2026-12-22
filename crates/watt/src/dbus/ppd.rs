use std::{
  future::Future,
  marker::PhantomData,
  str::FromStr as _,
  sync::Arc,
};

use dbus::{
  Message,
  arg::{
    AppendAll,
    PropMap,
    RefArg,
    Variant,
  },
  channel::Sender as _,
  nonblock::{
    Proxy,
    SyncConnection,
  },
};
use dbus_crossroads::{
  Crossroads,
  IfaceToken,
  MethodErr,
};
use tokio::sync::RwLock;

use super::{
  HasState,
  access_denied,
  auth::Caller,
  authorize_caller,
  caller_from_message,
  connection::CALL_TIMEOUT,
  interface_data,
  invalid_args,
  property_from_state,
};
use crate::{
  profile::{
    PowerProfile,
    ProfileHold,
    ReleaseHoldError,
  },
  system::DaemonState,
};

pub(crate) const PATH: &str = "/net/hadess/PowerProfiles";
pub(crate) const INTERFACE: &str = "net.hadess.PowerProfiles";

/// Since power-profiles-daemon 0.20, both names expose the same state.
/// KDE Plasma 6 and `powerprofilesctl` 0.30 use only the `UPower` name.
pub(crate) const OBJECTS: [(&str, &str); 2] = [
  (PATH, INTERFACE),
  (
    "/org/freedesktop/UPower/PowerProfiles",
    "org.freedesktop.UPower.PowerProfiles",
  ),
];

const DRIVER_NAME: &str = "watt";

#[derive(Clone)]
pub struct PowerProfilesInterface {
  state: Arc<RwLock<DaemonState>>,
}

impl HasState for PowerProfilesInterface {
  fn state(&self) -> &Arc<RwLock<DaemonState>> {
    &self.state
  }
}

impl PowerProfilesInterface {
  pub const fn new(state: Arc<RwLock<DaemonState>>) -> Self {
    Self { state }
  }

  async fn add_owner_hold(
    &self,
    owner: &str,
    profile: PowerProfile,
    reason: String,
    application_id: String,
    is_connected: impl Future<Output = Result<bool, MethodErr>>,
  ) -> Result<u32, MethodErr> {
    let disconnected = || access_denied("D-Bus caller disconnected");
    let check = self.state.write().await.begin_profile_owner_check(owner);
    if !is_connected.await? {
      return Err(disconnected());
    }
    self
      .state
      .write()
      .await
      .add_checked_profile_hold(check, profile, reason, application_id)
      .ok_or_else(disconnected)
  }

  async fn set_active_profile(
    &self,
    connection: Arc<SyncConnection>,
    caller: Caller,
    profile: String,
  ) -> Result<(), MethodErr> {
    authorize_caller(
      Arc::clone(&connection),
      caller,
      "dev.notashelf.watt.set-profile",
    )
    .await?;
    let profile = PowerProfile::from_str(&profile).map_err(|_| {
      invalid_args(format!(
        "invalid profile: {profile}, valid: performance, balanced, power-saver"
      ))
    })?;
    let released = self
      .state
      .write()
      .await
      .set_active_profile(profile)
      .map_err(|error| MethodErr::failed(&error))?;
    notify_holds_changed(&connection, &self.state, &released).await;
    log::info!(
      "D-Bus: active profile set to {profile}",
      profile = profile.as_str()
    );
    Ok(())
  }

  async fn hold_profile(
    &self,
    connection: Arc<SyncConnection>,
    caller: Caller,
    profile: String,
    reason: String,
    application_id: String,
  ) -> Result<u32, MethodErr> {
    let sender = caller.sender.clone();
    authorize_caller(
      Arc::clone(&connection),
      caller,
      "dev.notashelf.watt.hold-profile",
    )
    .await?;
    let profile = PowerProfile::from_str(&profile)
      .map_err(|_| invalid_args(format!("invalid profile: {profile}")))?;
    if profile == PowerProfile::Balanced {
      return Err(invalid_args(
        "profile holds only support performance and power-saver",
      ));
    }

    let bus = Proxy::new(
      "org.freedesktop.DBus",
      "/org/freedesktop/DBus",
      CALL_TIMEOUT,
      Arc::clone(&connection),
    );
    let owner = sender.clone();
    let is_connected = async move {
      let (connected,): (bool,) = bus
        .method_call("org.freedesktop.DBus", "NameHasOwner", (owner,))
        .await
        .map_err(|error| MethodErr::failed(&error))?;
      Ok(connected)
    };
    let cookie = self
      .add_owner_hold(&sender, profile, reason, application_id, is_connected)
      .await?;
    log::info!("D-Bus profile hold added, cookie={cookie}");
    notify_holds_changed(&connection, &self.state, &[]).await;
    Ok(cookie)
  }

  async fn release_profile(
    &self,
    connection: Arc<SyncConnection>,
    caller: Caller,
    cookie: u32,
  ) -> Result<(), MethodErr> {
    let owner = caller.sender.clone();
    let released = self
      .state
      .write()
      .await
      .release_profile_hold_for(cookie, Some(&owner));
    match released {
      Err(ReleaseHoldError::NotOwner) => {
        authorize_caller(
          Arc::clone(&connection),
          caller,
          "dev.notashelf.watt.release-any-profile-hold",
        )
        .await?;
        self
          .state
          .write()
          .await
          .release_profile_hold_for(cookie, None)
      },
      released => released,
    }
    .map_err(|error| {
      match error {
        ReleaseHoldError::NotOwner => access_denied(error.to_string()),
        ReleaseHoldError::NotFound(_) => invalid_args(error.to_string()),
      }
    })?;
    log::info!("D-Bus profile hold released, cookie={cookie}");
    notify_holds_changed(&connection, &self.state, &[cookie]).await;
    Ok(())
  }
}

/// Send the profile and hold values together. KDE's powerdevil ignores
/// invalidations and only reads the changed values in `PropertiesChanged`.
pub(crate) async fn notify_holds_changed(
  connection: &Arc<SyncConnection>,
  state: &RwLock<DaemonState>,
  released: &[u32],
) {
  let (profile, holds) = {
    let state = state.read().await;
    (state.active_profile(), state.profile_holds())
  };
  let changed = prop_map([
    ("ActiveProfile", boxed(profile.as_str().to_owned())),
    ("PerformanceInhibited", boxed(performance_inhibited(&holds))),
    ("ActiveProfileHolds", boxed(active_profile_holds(holds))),
  ]);
  if let Err(error) = profile_properties_changed(connection, &changed) {
    log::warn!("failed to emit profile change signal: {error}");
  }
  for &cookie in released {
    for (path, interface) in OBJECTS {
      if let Err(error) =
        send_signal(connection, path, interface, "ProfileReleased", (cookie,))
      {
        log::warn!("failed to emit ProfileReleased signal: {error}");
      }
    }
  }
}

fn active_profile_holds(holds: Vec<ProfileHold>) -> Vec<PropMap> {
  holds
    .into_iter()
    .map(|hold| {
      prop_map([
        ("Profile", boxed(hold.profile.as_str().to_owned())),
        ("Reason", boxed(hold.reason)),
        ("ApplicationId", boxed(hold.application_id)),
      ])
    })
    .collect()
}

fn performance_inhibited(holds: &[ProfileHold]) -> String {
  holds
    .first()
    .map_or_else(String::new, |hold| hold.reason.clone())
}

pub(crate) fn register(
  crossroads: &mut Crossroads,
  connection: Arc<SyncConnection>,
  interface: &'static str,
) -> IfaceToken<PowerProfilesInterface> {
  crossroads.register(interface, move |builder| {
    builder
      .property::<String, _>("ActiveProfile")
      .get_async(|mut context, data: &mut PowerProfilesInterface| {
        let state = Arc::clone(&data.state);
        async move {
          let profile = state.read().await.active_profile();
          context.reply(Ok(profile.as_str().to_owned()))
        }
      })
      .set_async({
        let connection = Arc::clone(&connection);
        move |mut context, data: &mut PowerProfilesInterface, profile| {
          let data = data.clone();
          let connection = Arc::clone(&connection);
          #[expect(
            clippy::expect_used,
            reason = "Crossroads invokes a setter only for a property request"
          )]
          let request = context.message().expect("D-Bus property request");
          let caller = caller_from_message(request);
          async move {
            let result = match caller {
              Ok(caller) => {
                data.set_active_profile(connection, caller, profile).await
              },
              Err(error) => Err(error),
            };
            context.reply_noemit(result);
            PhantomData::<Option<String>>
          }
        }
      });

    builder
      .property::<Vec<PropMap>, _>("Profiles")
      .get(|_, _: &mut PowerProfilesInterface| Ok(profiles()));
    builder
      .property::<Vec<String>, _>("Actions")
      .get(|_, _: &mut PowerProfilesInterface| Ok(Vec::new()));
    builder.property::<String, _>("Version").get(
      |_, _: &mut PowerProfilesInterface| {
        Ok(env!("CARGO_PKG_VERSION").to_owned())
      },
    );
    property_from_state(builder, "PerformanceDegraded", |s| {
      s.performance_degraded().unwrap_or_default().to_owned()
    });
    property_from_state(builder, "PerformanceInhibited", |s| {
      performance_inhibited(&s.profile_holds())
    });
    property_from_state(builder, "ActiveProfileHolds", |s| {
      active_profile_holds(s.profile_holds())
    });

    builder.method_with_cr_async(
      "HoldProfile",
      ("profile", "reason", "application_id"),
      ("cookie",),
      {
        let connection = Arc::clone(&connection);
        move |mut context, crossroads, args: (String, String, String)| {
          let data = interface_data::<PowerProfilesInterface>(
            crossroads,
            context.path(),
          );
          let connection = Arc::clone(&connection);
          let caller = caller_from_message(context.message());
          async move {
            let (profile, reason, application_id) = args;
            let result = match caller {
              Ok(caller) => {
                data
                  .hold_profile(
                    connection,
                    caller,
                    profile,
                    reason,
                    application_id,
                  )
                  .await
                  .map(|cookie| (cookie,))
              },
              Err(error) => Err(error),
            };
            context.reply(result)
          }
        }
      },
    );
    builder.method_with_cr_async("ReleaseProfile", ("cookie",), (), {
      let connection = connection;
      move |mut context, crossroads, (cookie,): (u32,)| {
        let data =
          interface_data::<PowerProfilesInterface>(crossroads, context.path());
        let connection = Arc::clone(&connection);
        let caller = caller_from_message(context.message());
        async move {
          let result = match caller {
            Ok(caller) => {
              data.release_profile(connection, caller, cookie).await
            },
            Err(error) => Err(error),
          };
          context.reply(result)
        }
      }
    });
    builder.signal::<(u32,), _>("ProfileReleased", ("cookie",));
  })
}

/// Follow power-profiles-daemon's order, lowest power first.
fn profiles() -> Vec<PropMap> {
  PowerProfile::all()
    .iter()
    .rev()
    .map(|profile| {
      prop_map([
        ("Profile", boxed(profile.as_str().to_owned())),
        ("Driver", boxed(DRIVER_NAME.to_owned())),
        ("CpuDriver", boxed(DRIVER_NAME.to_owned())),
      ])
    })
    .collect()
}

pub(crate) fn boxed(
  value: impl RefArg + 'static,
) -> Variant<Box<dyn RefArg + 'static>> {
  Variant(Box::new(value))
}

pub(crate) fn prop_map<const N: usize>(
  entries: [(&str, Variant<Box<dyn RefArg + 'static>>); N],
) -> PropMap {
  entries
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value))
    .collect()
}

pub(crate) fn properties_changed(
  connection: &Arc<SyncConnection>,
  path: &str,
  interface: &str,
  property: &str,
) -> Result<(), dbus::Error> {
  send_signal(
    connection,
    path,
    "org.freedesktop.DBus.Properties",
    "PropertiesChanged",
    (interface.to_owned(), PropMap::new(), vec![
      property.to_owned(),
    ]),
  )
}

pub(crate) fn profile_properties_changed(
  connection: &Arc<SyncConnection>,
  changed: &PropMap,
) -> Result<(), dbus::Error> {
  for (path, interface) in OBJECTS {
    send_signal(
      connection,
      path,
      "org.freedesktop.DBus.Properties",
      "PropertiesChanged",
      (interface, changed, Vec::<String>::new()),
    )?;
  }
  Ok(())
}

pub(crate) fn send_signal<A: AppendAll>(
  connection: &Arc<SyncConnection>,
  path: &str,
  interface: &str,
  member: &str,
  args: A,
) -> Result<(), dbus::Error> {
  let mut message = Message::new_signal(path, interface, member)
    .map_err(|error| dbus::Error::new_failed(&error))?;
  message.append_all(args);
  connection
    .send(message)
    .map(|_| ())
    .map_err(|()| dbus::Error::new_failed("failed to queue D-Bus signal"))
}
