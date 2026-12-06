use std::sync::Arc;

use dbus::{
  Message,
  arg::{
    Append,
    Arg,
    RefArg,
  },
  nonblock::SyncConnection,
};
use dbus_crossroads::{
  IfaceBuilder,
  MethodErr,
};
use tokio::sync::RwLock;

use crate::system::DaemonState;

mod auth;
pub mod client;
mod connection;
pub mod ppd;
pub mod server;
pub mod watt;

#[cfg(test)] pub(crate) mod test_support;

pub(crate) fn failed(message: impl Into<String>) -> MethodErr {
  ("org.freedesktop.DBus.Error.Failed", message.into()).into()
}

pub(crate) fn invalid_args(message: impl Into<String>) -> MethodErr {
  ("org.freedesktop.DBus.Error.InvalidArgs", message.into()).into()
}

pub(crate) fn limits(message: impl Into<String>) -> MethodErr {
  ("org.freedesktop.DBus.Error.LimitsExceeded", message.into()).into()
}

pub(crate) fn access_denied(message: impl Into<String>) -> MethodErr {
  ("org.freedesktop.DBus.Error.AccessDenied", message.into()).into()
}

pub(crate) fn not_supported(message: impl Into<String>) -> MethodErr {
  ("org.freedesktop.DBus.Error.NotSupported", message.into()).into()
}

pub(crate) fn caller_from_message(
  message: &Message,
) -> Result<auth::Caller, MethodErr> {
  auth::Caller::from_message(message)
    .map_err(|error| access_denied(error.to_string()))
}

pub(crate) async fn authorize_caller(
  connection: Arc<SyncConnection>,
  caller: auth::Caller,
  action: &str,
) -> Result<(), MethodErr> {
  auth::authorize(connection, caller, action)
    .await
    .map_err(|error| access_denied(error.to_string()))
}

pub(crate) trait HasState: Send + 'static {
  fn state(&self) -> &Arc<RwLock<DaemonState>>;
}

pub(crate) fn property_from_state<I, T>(
  builder: &mut IfaceBuilder<I>,
  name: &str,
  value: fn(&DaemonState) -> T,
) where
  I: HasState,
  T: Arg + Append + RefArg + Send + 'static,
{
  builder
    .property::<T, _>(name)
    .get_async(move |mut context, data: &mut I| {
      let state = data.state().clone();
      async move {
        let value = value(&*state.read().await);
        context.reply(Ok(value))
      }
    });
}
