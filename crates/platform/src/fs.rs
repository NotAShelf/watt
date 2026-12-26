#[cfg(any(test, feature = "fixtures"))]
use std::cell::RefCell;
#[cfg(not(any(test, feature = "fixtures")))]
use std::fs::{
  read_to_string as read_raw,
  write as write_raw,
};
#[cfg(not(any(test, feature = "fixtures")))]
use std::sync::Mutex;
use std::{
  cell::Cell,
  collections::{
    BTreeMap,
    BTreeSet,
  },
  env,
  error,
  fs,
  io,
  path::{
    Path,
    PathBuf,
  },
  str,
  sync::{
    Arc,
    OnceLock,
  },
};

use misstep::{
  OptionExt as _,
  ResultExt as _,
  bail,
};

#[cfg(any(test, feature = "fixtures"))]
use crate::test_support::{
  read_raw,
  write_raw,
};
use crate::vm::{
  DirtyLimit,
  DirtyValue,
};

static SYSTEM_ROOT: OnceLock<Option<PathBuf>> = OnceLock::new();
thread_local! {
  static WRITING_RULE: Cell<Option<Arc<RuleOrigin>>> = const { Cell::new(None) };
}
#[cfg(not(any(test, feature = "fixtures")))]
static MANAGED_SETTINGS: OnceLock<Mutex<ManagedSettings>> = OnceLock::new();
#[cfg(any(test, feature = "fixtures"))]
thread_local! {
  static TEST_SYSTEM_ROOT: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
  static TEST_MANAGED_SETTINGS: RefCell<ManagedSettings> = RefCell::new(ManagedSettings::default());
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum ReadbackKind {
  #[default]
  Ordinary,
  DriverTranslated,
}

/// The rule whose action successfully requested a managed value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleOrigin {
  pub name:     String,
  pub priority: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setting<T> {
  pub value: T,
  rule:      Option<Arc<RuleOrigin>>,
}

impl<T> From<T> for Setting<T> {
  fn from(value: T) -> Self {
    Self { value, rule: None }
  }
}

impl From<&str> for Setting<String> {
  fn from(value: &str) -> Self {
    Self::from(value.to_owned())
  }
}

impl<T> Setting<T> {
  pub fn set_rule(&mut self, rule: &Arc<RuleOrigin>) {
    self.rule = Some(Arc::clone(rule));
  }

  /// Attribute only the writes performed by this synchronous operation.
  pub fn apply<R>(&self, write: impl FnOnce(&T) -> R) -> R {
    struct RestoreRule(Option<Arc<RuleOrigin>>);
    impl Drop for RestoreRule {
      fn drop(&mut self) {
        WRITING_RULE.set(self.0.take());
      }
    }

    let _restore = RestoreRule(WRITING_RULE.replace(self.rule.clone()));
    write(&self.value)
  }
}

/// Keep the higher-priority value, preferring the first on a tie.
pub fn prefer<T: Clone>(
  first: Option<Setting<T>>,
  second: &Option<Setting<T>>,
) -> Option<Setting<T>> {
  match (&first, second) {
    (None, _) => second.clone(),
    (Some(first), Some(second))
      if first.rule.as_ref().map(|rule| rule.priority)
        < second.rule.as_ref().map(|rule| rule.priority) =>
    {
      Some(second.clone())
    },
    _ => first,
  }
}

macro_rules! impl_delta {
  ($ty:ty { $($field:ident),+ $(,)?; plain: [$($plain:ident),+ $(,)?] }) => {
    impl $ty {
      pub const fn is_some(&self) -> bool {
        true $(&& self.$field.is_some())+ $(&& self.$plain.is_some())+
      }

      pub fn or(self, that: &Self) -> Self {
        Self {
          $($field: crate::fs::prefer(self.$field, &that.$field),)+
          $($plain: self.$plain.or(that.$plain),)+
        }
      }
    }
  };
  ($ty:ty { $($field:ident),+ $(,)? }) => {
    impl $ty {
      pub const fn is_some(&self) -> bool {
        true $(&& self.$field.is_some())+
      }

      pub fn or(self, that: &Self) -> Self {
        Self {
          $($field: crate::fs::prefer(self.$field, &that.$field),)+
        }
      }
    }
  };
}

pub(crate) use impl_delta;

/// Joins all errors into one.
pub(crate) fn combine_failures(
  results: impl IntoIterator<Item = Option<misstep::Result<()>>>,
) -> misstep::Result<()> {
  let failures: Vec<_> = results
    .into_iter()
    .flatten()
    .filter_map(|result| result.err().map(|error| format!("{error}")))
    .collect();
  if !failures.is_empty() {
    bail!("{}", failures.join("; "));
  }
  Ok(())
}

fn writing_rule() -> Option<RuleOrigin> {
  WRITING_RULE.with(|slot| {
    let rule = slot.take();
    let owned = rule.as_deref().cloned();
    slot.set(rule);
    owned
  })
}

#[derive(Debug)]
struct ManagedSetting {
  original:      String,
  last_written:  String,
  observed:      Option<String>,
  readback_kind: ReadbackKind,
  generation:    u64,
  rule:          Option<RuleOrigin>,
  cpu_policy:    Option<PathBuf>,
}

impl ManagedSetting {
  fn record_write(&mut self, value: &str) {
    value.clone_into(&mut self.last_written);
    self.observed = None;
    self.readback_kind = ReadbackKind::Ordinary;
  }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedSetting {
  pub path:      PathBuf,
  pub requested: String,
  pub observed:  Option<String>,
  pub rule:      Option<RuleOrigin>,
  readback_kind: ReadbackKind,
}

impl AppliedSetting {
  #[must_use]
  pub fn is_verified(&self) -> bool {
    self
      .observed
      .as_deref()
      .is_some_and(|observed| equivalent_value(observed, &self.requested))
  }

  #[must_use]
  pub fn verification(&self) -> &'static str {
    if self.is_verified() {
      return "verified";
    }

    if self.readback_kind == ReadbackKind::DriverTranslated {
      return "translated";
    }

    match self.observed {
      Some(_)
        if self.path.file_name().is_some_and(|name| {
          matches!(name.to_str(), Some("scaling_min_freq" | "scaling_max_freq"))
        }) =>
      {
        "clamped"
      },
      Some(_) => "mismatch",
      None => "unverified",
    }
  }
}

#[derive(Clone, Debug)]
struct ManagedDirtyLimit {
  original:   DirtyValue,
  owned:      DirtyValue,
  applied:    AppliedSetting,
  generation: u64,
}

#[derive(Default, Debug)]
struct ManagedSettings {
  active:          bool,
  generation:      u64,
  settings:        BTreeMap<PathBuf, ManagedSetting>,
  dirty_limits:    BTreeMap<DirtyLimit, ManagedDirtyLimit>,
  scan_protection: BTreeMap<&'static str, BTreeSet<PathBuf>>,
}

/// Keep originals for previously discovered roots that still exist but could
/// not be scanned. Successful rediscovery or physical removal clears them.
pub fn protect_scan_failures(
  subsystem: &'static str,
  previous: &[PathBuf],
  current: impl IntoIterator<Item = PathBuf>,
) {
  let current: BTreeSet<_> = current.into_iter().map(path).collect();
  with_managed_settings(|settings| {
    let protected = settings.scan_protection.entry(subsystem).or_default();
    protected.extend(previous.iter().map(path));
    protected.retain(|root| {
      if current.contains(root) {
        return false;
      }
      if root.try_exists().unwrap_or(true) {
        return true;
      }
      settings.settings.retain(|path, _| !path.starts_with(root));
      false
    });
  });
}

fn retain_unavailable_settings(settings: &mut ManagedSettings) {
  for (path, setting) in &mut settings.settings {
    let protected = path.ancestors().any(|ancestor| {
      settings
        .scan_protection
        .values()
        .any(|roots| roots.contains(ancestor))
    });
    if protected {
      setting.generation = settings.generation;
    }
  }
}

#[derive(Debug, Clone)]
pub struct RestoreFailure {
  pub path:    PathBuf,
  pub message: String,
}

impl RestoreFailure {
  #[must_use]
  pub fn blocks_cpu_offline(
    &self,
    online: &Path,
    policy: Option<&Path>,
  ) -> bool {
    self.path != online
      && (online
        .parent()
        .is_some_and(|root| self.path.starts_with(root))
        || policy.is_some_and(|root| self.path.starts_with(root)))
  }
}

pub struct SettingsGuard;

impl Drop for SettingsGuard {
  fn drop(&mut self) {
    for failure in restore_all_settings() {
      log::error!("{}: {}", failure.path.display(), failure.message);
    }
  }
}

fn system_root() -> Option<PathBuf> {
  #[cfg(any(test, feature = "fixtures"))]
  if let Some(root) = TEST_SYSTEM_ROOT.with(|root| root.borrow().clone()) {
    return Some(root);
  }

  SYSTEM_ROOT
    .get_or_init(|| env::var_os("WATT_SYSTEM_ROOT").map(PathBuf::from))
    .clone()
}

/// Resolves system paths under `WATT_SYSTEM_ROOT` when configured.
///
/// The default remains the real host filesystem. The alternate root is for
/// unprivileged tests and must contain the same absolute-path layout.
///
/// # Panics
///
/// In tests or with the `fixtures` feature, panics on absolute paths unless
/// a `SystemFixture` or `WATT_SYSTEM_ROOT` provides a root.
pub fn path(path: impl AsRef<Path>) -> PathBuf {
  let path = path.as_ref();
  let Some(root) = system_root() else {
    #[cfg(any(test, feature = "fixtures"))]
    assert!(
      !path.is_absolute(),
      "refusing to resolve host path '{}' in a test without a SystemFixture \
       or WATT_SYSTEM_ROOT",
      path.display()
    );
    return path.to_owned();
  };

  if path.starts_with(&root) {
    return path.to_owned();
  }

  path
    .strip_prefix("/")
    .map_or_else(|_| path.to_owned(), |relative| root.join(relative))
}

/// Resolves a system path and follows its symlinks, or returns `None` if
/// absent.
///
/// # Errors
///
/// Returns an error if canonicalization fails for a reason other than the
/// path being absent.
pub fn canonicalize(
  input: impl AsRef<Path>,
) -> misstep::Result<Option<PathBuf>> {
  let path = path(input);
  match fs::canonicalize(&path) {
    Ok(path) => Ok(Some(path)),
    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
    Err(error) => {
      Err(error)
        .with_context(|| format!("failed to resolve '{}'", path.display()))
        .map_err(Into::into)
    },
  }
}

pub fn exists(input: impl AsRef<Path>) -> bool {
  path(input).exists()
}

pub fn known_missing(input: impl AsRef<Path>) -> bool {
  matches!(path(input).try_exists(), Ok(false))
}

/// Opens a system directory, or returns `None` if it is absent.
///
/// # Errors
///
/// Returns an error if the directory cannot be opened for a reason other than
/// being absent. Iterating the returned directory can report further errors.
pub fn read_dir(
  input: impl AsRef<Path>,
) -> misstep::Result<Option<fs::ReadDir>> {
  let path = path(input);

  match fs::read_dir(&path) {
    Ok(entries) => Ok(Some(entries)),

    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),

    Err(error) => {
      Err(error)
        .context(format!(
          "failed to read directory '{path}'",
          path = path.display(),
        ))
        .map_err(Into::into)
    },
  }
}

/// Devices discovered in a sysfs directory and per-device scan failures.
#[derive(Debug)]
pub struct Inventory<T> {
  pub devices:  Vec<T>,
  pub failures: Vec<String>,
}

impl<T> Inventory<T> {
  /// Scans entries in name order. `scan` returns `None` for entries that are
  /// not devices of this kind.
  pub(crate) fn scan_entries(
    entries: fs::ReadDir,
    kind: &str,
    scan: impl Fn(&fs::DirEntry) -> misstep::Result<Option<T>>,
  ) -> Self {
    let mut entries: Vec<_> = entries.collect();
    entries
      .sort_by_key(|entry| entry.as_ref().ok().map(fs::DirEntry::file_name));

    let mut inventory = Self {
      devices:  Vec::new(),
      failures: Vec::new(),
    };
    for entry in entries {
      let result: misstep::Result<_> = entry
        .with_context(|| format!("failed to read {kind} entry"))
        .map_err(Into::into)
        .and_then(|entry| scan(&entry));
      match result {
        Ok(Some(device)) => inventory.devices.push(device),
        Ok(None) => {},
        Err(error) => inventory.failures.push(format!("{error}")),
      }
    }
    inventory
  }

  /// Logs partial failures and fails only if every scan failed.
  pub(crate) fn into_devices(self, kind: &str) -> misstep::Result<Vec<T>> {
    if self.devices.is_empty() && !self.failures.is_empty() {
      bail!("all {kind} scans failed: {}", self.failures.join("; "));
    }
    for failure in self.failures {
      log::warn!("{kind} discovery failed: {failure}");
    }
    Ok(self.devices)
  }
}

/// Reads and trims a system file, or returns `None` if it is absent.
///
/// # Errors
///
/// Returns an error on invalid UTF-8 or a read error other than the file
/// being absent.
pub fn read(input: impl AsRef<Path>) -> misstep::Result<Option<String>> {
  let path = path(input);

  match read_raw(&path) {
    Ok(string) => Ok(Some(string.trim().to_owned())),

    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),

    Err(error) => {
      Err(error)
        .context(format!("failed to read '{path}'", path = path.display()))
        .map_err(Into::into)
    },
  }
}

/// Reads and parses a system file, or returns `None` if it is absent.
///
/// # Errors
///
/// Propagates read errors from [`read`] and returns an error if parsing the
/// trimmed contents as `N` fails.
pub fn read_n<N: str::FromStr>(
  path: impl AsRef<Path>,
) -> misstep::Result<Option<N>>
where
  N::Err: error::Error + Send + Sync + 'static,
{
  let path = path.as_ref();

  let Some(content) = read(path)? else {
    return Ok(None);
  };
  let number = content.parse::<N>().with_context(|| {
    format!(
      "failed to parse contents of '{path}' as a unsigned number",
      path = path.display(),
    )
  })?;
  Ok(Some(number))
}

/// Writes a value to a system file, tracking the original when settings are
/// managed.
///
/// # Errors
///
/// Returns an error if the write fails or if the original value cannot be
/// read when it needs to be saved for restoration.
pub fn write(input: impl AsRef<Path>, value: &str) -> misstep::Result<()> {
  let path = path(input);
  let (track, capture_original) = with_managed_settings(|settings| {
    (settings.active, !settings.settings.contains_key(&path))
  });
  let original = (track && capture_original)
    .then(|| read_raw(&path).map(|value| normalize_value(&value).to_owned()))
    .transpose()
    .with_context(|| {
      format!("failed to read original value of '{}'", path.display())
    })?;

  write_untracked(&path, value)?;

  if track {
    with_managed_settings(|settings| {
      let generation = settings.generation;
      let rule = writing_rule();
      if let Some(setting) = settings.settings.get_mut(&path) {
        setting.record_write(value);
        setting.generation = generation;
        setting.rule = rule;
      } else if let Some(original) = original {
        settings.settings.insert(path, ManagedSetting {
          original,
          last_written: value.to_owned(),
          observed: None,
          readback_kind: ReadbackKind::Ordinary,
          generation,
          rule,
          cpu_policy: None,
        });
      }
    });
  }

  Ok(())
}

pub(crate) fn write_untracked(path: &Path, value: &str) -> misstep::Result<()> {
  write_raw(path, value).with_context(|| {
    format!(
      "failed to write '{value}' to '{path}'",
      path = path.display(),
    )
  })?;
  Ok(())
}

pub(crate) fn write_dirty_limit(
  limit: DirtyLimit,
  requested: DirtyValue,
) -> misstep::Result<()> {
  let current = limit.read()?;
  let mut owned = current;
  let result = limit.set(requested, &mut owned);
  if result.is_ok() || current != owned {
    with_managed_settings(|managed| {
      if !managed.active {
        return;
      }

      let original = managed
        .dirty_limits
        .get(&limit)
        .map_or(current, |entry| entry.original);
      managed.dirty_limits.insert(limit, ManagedDirtyLimit {
        original,
        owned,
        applied: AppliedSetting {
          path:          path(limit.control(requested)),
          requested:     requested.number().to_string(),
          observed:      result.is_ok().then(|| owned.number().to_string()),
          rule:          writing_rule(),
          readback_kind: ReadbackKind::Ordinary,
        },
        generation: managed.generation,
      });
    });
  }
  result
}

pub(crate) fn write_verified(
  path: impl AsRef<Path>,
  value: &str,
  setting: &str,
) -> misstep::Result<()> {
  let path = path.as_ref();
  if read(path)?.is_some_and(|observed| observed == value) {
    keep_setting(path, value);
    return Ok(());
  }

  let observed = write_observed(path, value, setting)?;

  if observed != value {
    bail!("{setting} did not retain '{value}'; observed '{observed}'");
  }

  Ok(())
}

pub(crate) fn write_observed(
  path: impl AsRef<Path>,
  value: &str,
  setting: &str,
) -> misstep::Result<String> {
  let path = path.as_ref();
  write(path, value)?;
  let observed = read(path)?
    .with_context(|| format!("{setting} disappeared after it was written"))?;
  observe(path, &observed);
  Ok(observed)
}

pub fn observe(input: impl AsRef<Path>, observed: impl Into<String>) {
  record_observation(input, observed, ReadbackKind::Ordinary);
}

pub(crate) fn observe_translation(
  input: impl AsRef<Path>,
  observed: impl Into<String>,
) {
  record_observation(input, observed, ReadbackKind::DriverTranslated);
}

fn record_observation(
  input: impl AsRef<Path>,
  observed: impl Into<String>,
  readback_kind: ReadbackKind,
) {
  let path = path(input);
  let observed = observed.into();
  with_managed_settings(|settings| {
    if let Some(setting) = settings.settings.get_mut(&path) {
      setting.observed = Some(observed);
      setting.readback_kind = readback_kind;
    }
  });
}

/// The value last written to a managed path and the readback it produced.
pub(crate) fn last_readback(
  input: impl AsRef<Path>,
) -> Option<(String, String)> {
  let path = path(input);
  with_managed_settings(|settings| {
    let setting = settings.settings.get(&path)?;
    Some((setting.last_written.clone(), setting.observed.clone()?))
  })
}

pub fn keep_setting(input: impl AsRef<Path>, observed: impl Into<String>) {
  let path = path(input);
  let observed = observed.into();
  with_managed_settings(|settings| {
    let generation = settings.generation;
    let rule = writing_rule();
    if let Some(setting) = settings.settings.get_mut(&path) {
      setting.generation = generation;
      setting.rule = rule;
      setting.observed = Some(observed);
      setting.readback_kind = ReadbackKind::Ordinary;
    }
  });
}

/// Keeps an owned setting out of this iteration's unused-setting restore.
pub fn retain_setting(input: impl AsRef<Path>) {
  let path = path(input);
  with_managed_settings(|settings| {
    if let Some(setting) = settings.settings.get_mut(&path) {
      setting.generation = settings.generation;
    }
  });
}

/// Records the policy that may become inaccessible when an owned CPU goes
/// offline.
pub(crate) fn remember_cpu_policy(online: impl AsRef<Path>, policy: &Path) {
  let online = path(online);
  with_managed_settings(|settings| {
    if let Some(setting) = settings.settings.get_mut(&online)
      && setting.original == "0"
      && setting.cpu_policy.as_deref() != Some(policy)
    {
      setting.cpu_policy = Some(policy.to_owned());
    }
  });
}

/// Whether this iteration will return an unmanaged CPU to its offline baseline.
#[must_use]
pub fn pending_cpu_offline(online: impl AsRef<Path>) -> bool {
  let online = path(online);
  with_managed_settings(|settings| {
    settings.settings.get(&online).is_some_and(|setting| {
      setting.generation < settings.generation && setting.original == "0"
    })
  })
}

#[must_use]
pub fn applied_settings() -> Vec<AppliedSetting> {
  with_managed_settings(|settings| {
    let mut applied: Vec<_> = settings
      .settings
      .iter()
      .map(|(path, setting)| {
        AppliedSetting {
          path:          path.clone(),
          requested:     setting.last_written.clone(),
          observed:      setting.observed.clone(),
          rule:          setting.rule.clone(),
          readback_kind: setting.readback_kind,
        }
      })
      .chain(
        settings
          .dirty_limits
          .values()
          .map(|entry| entry.applied.clone()),
      )
      .collect();
    applied.sort_unstable_by(|left, right| left.path.cmp(&right.path));
    applied
  })
}

/// Whether Watt owns a previously applied setting at this path.
pub fn is_managed(input: impl AsRef<Path>) -> bool {
  let path = path(input);
  with_managed_settings(|settings| {
    settings.settings.contains_key(&path)
      || settings
        .dirty_limits
        .values()
        .any(|entry| entry.applied.path == path)
  })
}

#[must_use]
pub const fn manage_settings() -> SettingsGuard {
  SettingsGuard
}

pub fn begin_settings_iteration() {
  with_managed_settings(|settings| {
    settings.active = true;
    settings.generation = settings.generation.wrapping_add(1);
    retain_unavailable_settings(settings);
  });
}

#[must_use]
pub fn restore_unmanaged_settings() -> Vec<RestoreFailure> {
  restore_settings(|applied, current| applied < current)
}

pub fn retire_settings_under(input: impl AsRef<Path>) {
  let path = path(input);
  with_managed_settings(|settings| {
    settings
      .settings
      .retain(|setting, _| !setting.starts_with(&path));
    settings
      .dirty_limits
      .retain(|_, entry| !entry.applied.path.starts_with(&path));
  });
}

fn restore_all_settings() -> Vec<RestoreFailure> {
  let failures = restore_settings(|_, _| true);
  with_managed_settings(|settings| settings.active = false);
  failures
}

fn with_managed_settings<T>(
  operation: impl FnOnce(&mut ManagedSettings) -> T,
) -> T {
  #[cfg(any(test, feature = "fixtures"))]
  {
    TEST_MANAGED_SETTINGS.with(|settings| operation(&mut settings.borrow_mut()))
  }

  #[cfg(not(any(test, feature = "fixtures")))]
  {
    #[expect(
      clippy::expect_used,
      reason = "A panic while updating ownership can leave restoration \
                records inconsistent"
    )]
    let mut settings = MANAGED_SETTINGS
      .get_or_init(|| Mutex::new(ManagedSettings::default()))
      .lock()
      .expect("managed settings lock poisoned");
    operation(&mut settings)
  }
}

enum RestoreTarget {
  File {
    path:       PathBuf,
    original:   String,
    owned:      String,
    cpu_policy: Option<PathBuf>,
  },
  DirtyLimit(DirtyLimit, ManagedDirtyLimit),
}

/// Ordering for restoring managed settings.
///
/// CPUs are brought back online before their controls are restored, frequency
/// bounds are expanded before dependent settings tighten, and CPUs are taken
/// back offline only after their controls have been restored.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RestoreOrder {
  BringCpuOnline,
  ExpandBounds,
  Standard,
  TakeCpuOffline,
}

impl RestoreTarget {
  fn sort_key(&self) -> (RestoreOrder, &Path) {
    match self {
      Self::File {
        path,
        original,
        owned,
        ..
      } => {
        let order = if path.ends_with("online") {
          match original.as_str() {
            "1" => RestoreOrder::BringCpuOnline,
            "0" => RestoreOrder::TakeCpuOffline,
            _ => RestoreOrder::Standard,
          }
        } else if restoration_expands_bounds(path, original, owned) {
          RestoreOrder::ExpandBounds
        } else {
          RestoreOrder::Standard
        };

        (order, path)
      },
      Self::DirtyLimit(_, entry) => {
        (RestoreOrder::Standard, &entry.applied.path)
      },
    }
  }

  fn restore(self, failures: &[RestoreFailure]) -> Option<RestoreFailure> {
    let (path, result) = match self {
      Self::File {
        path,
        original,
        owned,
        cpu_policy,
      } => {
        let taking_offline = original == "0" && path.ends_with("online");
        if taking_offline {
          let blocker = failures.iter().find(|failure| {
            failure.blocks_cpu_offline(&path, cpu_policy.as_deref())
          });
          if let Some(failure) = blocker {
            return Some(RestoreFailure {
              path,
              message: format!(
                "deferring CPU offlining: failed to restore {}",
                failure.path.display()
              ),
            });
          }
        }

        let result = restore_setting(&path, &original, &owned);
        if result.is_ok() {
          with_managed_settings(|managed| managed.settings.remove(&path));
        }

        (path, result)
      },
      Self::DirtyLimit(limit, mut entry) => {
        let result = restore_dirty_limit(limit, &mut entry);
        (entry.applied.path, result)
      },
    };

    result.err().map(|error| {
      RestoreFailure {
        path,
        message: format!("{error}"),
      }
    })
  }
}

fn restore_settings(
  should_restore: impl Fn(u64, u64) -> bool,
) -> Vec<RestoreFailure> {
  let mut targets: Vec<_> = with_managed_settings(|managed| {
    let generation = managed.generation;
    let files = managed
      .settings
      .iter()
      .filter(|(_, setting)| should_restore(setting.generation, generation))
      .map(|(path, setting)| {
        RestoreTarget::File {
          path:       path.clone(),
          original:   setting.original.clone(),
          owned:      setting
            .observed
            .as_ref()
            .unwrap_or(&setting.last_written)
            .clone(),
          cpu_policy: setting.cpu_policy.clone(),
        }
      });
    let dirty_limits = managed
      .dirty_limits
      .iter()
      .filter(|(_, entry)| should_restore(entry.generation, generation))
      .map(|(&limit, entry)| RestoreTarget::DirtyLimit(limit, entry.clone()));
    files.chain(dirty_limits).collect()
  });
  targets
    .sort_unstable_by(|left, right| left.sort_key().cmp(&right.sort_key()));
  let mut failures = Vec::new();
  for target in targets {
    if let Some(failure) = target.restore(&failures) {
      failures.push(failure);
    }
  }
  failures
}

fn restore_dirty_limit(
  limit: DirtyLimit,
  entry: &mut ManagedDirtyLimit,
) -> misstep::Result<()> {
  let current = limit.read()?;
  if current != entry.owned {
    log::warn!(
      "not restoring '{}' because its dirty limit changed outside Watt",
      entry.applied.path.display()
    );
  } else if let Err(error) = limit.set(entry.original, &mut entry.owned) {
    if entry.owned != current {
      entry.applied.rule = None;
      entry.applied.observed = None;
      with_managed_settings(|managed| {
        managed.dirty_limits.insert(limit, entry.clone());
      });
    }
    return Err(error);
  }

  with_managed_settings(|managed| managed.dirty_limits.remove(&limit));
  Ok(())
}

fn restoration_expands_bounds(
  path: &Path,
  original: &str,
  owned: &str,
) -> bool {
  let (Ok(original), Ok(owned)) =
    (original.trim().parse::<u64>(), owned.trim().parse::<u64>())
  else {
    return false;
  };
  match path.file_name().and_then(|name| name.to_str()) {
    Some("scaling_min_freq" | "min_freq_khz" | "min_perf_pct") => {
      original < owned
    },
    Some("scaling_max_freq" | "max_freq_khz" | "max_perf_pct") => {
      original > owned
    },
    _ => false,
  }
}

fn restore_setting(
  path: &Path,
  original: &str,
  owned: &str,
) -> misstep::Result<()> {
  let current =
    read_raw(path).context("failed to read setting before restoration")?;
  if restore_token(path, normalize_value(&current))
    != restore_token(path, owned)
  {
    log::warn!(
      "not restoring '{}' because it changed outside Watt",
      path.display()
    );
    return Ok(());
  }
  let original = restore_token(path, original);

  write_raw(path, original).context("failed to restore setting")?;
  with_managed_settings(|managed| {
    if let Some(setting) = managed.settings.get_mut(path) {
      setting.record_write(original);
      setting.rule = None;
    }
  });
  let observed = read_raw(path).context("failed to verify restored setting")?;
  let observed = normalize_value(&observed);
  let restored = restore_token(path, observed) == original.trim();
  observe(path, observed);
  if !restored {
    bail!("restored setting did not retain '{original}'");
  }
  Ok(())
}

fn restore_token<'a>(path: &Path, value: &'a str) -> &'a str {
  // AMD dynamic EPP reports the effective preference, which can change
  // without a write to the EPP control. Only the mode itself is writable.
  if path
    .file_name()
    .is_some_and(|name| name == crate::cpu::EPP_ATTRIBUTE)
    && crate::cpu::is_dynamic_epp_readback(value)
  {
    "dynamic"
  } else {
    value
  }
}

fn normalize_value(value: &str) -> &str {
  value
    .split_whitespace()
    .find_map(|value| {
      value
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
    })
    .unwrap_or_else(|| value.trim())
}

fn equivalent_value(observed: &str, expected: &str) -> bool {
  normalize_value(observed) == expected.trim()
}

#[cfg(any(test, feature = "fixtures"))]
pub struct SystemRootGuard {
  old: Option<PathBuf>,
}

#[cfg(any(test, feature = "fixtures"))]
pub fn set_system_root_for_tests(root: impl Into<PathBuf>) -> SystemRootGuard {
  SystemRootGuard {
    old: TEST_SYSTEM_ROOT
      .with(|configured| configured.replace(Some(root.into()))),
  }
}

#[cfg(any(test, feature = "fixtures"))]
impl Drop for SystemRootGuard {
  fn drop(&mut self) {
    TEST_SYSTEM_ROOT.with(|configured| {
      configured.replace(self.old.take());
    });
  }
}

#[cfg(test)]
mod tests {
  use std::{
    fs as stdfs,
    slice,
  };

  use super::*;
  use crate::test_support::SystemFixture;

  #[test]
  fn removed_device_discards_scan_protected_settings() {
    let fixture = SystemFixture::new();
    let root = fixture.path("/sys/block/test");
    let control = root.join("queue/read_ahead_kb");
    fixture.write(&control, "128");
    let _managed = manage_settings();
    begin_settings_iteration();
    write(&control, "256").unwrap();
    protect_scan_failures("disk", slice::from_ref(&root), []);
    begin_settings_iteration();
    assert!(restore_unmanaged_settings().is_empty());
    assert_eq!(read(&control).unwrap().as_deref(), Some("256"));

    stdfs::remove_dir_all(&root).unwrap();
    protect_scan_failures("disk", &[], []);
    begin_settings_iteration();
    assert!(restore_unmanaged_settings().is_empty());
    assert_eq!(applied_settings(), []);
  }

  #[test]
  fn restore_readback_failure_drops_stale_rule_origin() {
    let fixture = SystemFixture::new();
    let control = fixture.path("/sys/test/control");
    fixture.write(&control, "original");
    let _managed = manage_settings();
    begin_settings_iteration();
    let mut request = Setting::from("requested".to_owned());
    request.set_rule(&Arc::new(RuleOrigin {
      name:     "removed-rule".into(),
      priority: 10,
    }));
    request.apply(|value| write(&control, value)).unwrap();
    let written = applied_settings().remove(0);
    assert_eq!(written.rule.unwrap().name, "removed-rule");
    fixture.clear_io(&control);
    fixture.fail_read_after_write(&control, io::ErrorKind::PermissionDenied);
    begin_settings_iteration();
    assert_eq!(restore_unmanaged_settings().len(), 1);
    let setting = applied_settings().remove(0);
    assert_eq!(setting.requested, "original");
    assert_eq!(setting.rule, None);
    fixture.clear_io(&control);
    assert!(restore_unmanaged_settings().is_empty());
    assert_eq!(read(&control).unwrap().as_deref(), Some("original"));
  }

  #[test]
  fn write_fails_without_a_readable_original() {
    let fixture = SystemFixture::new();
    let control = fixture.path("/sys/test/control");
    fixture.write(&control, "original");
    let _managed = manage_settings();
    begin_settings_iteration();
    fixture.fail_read(&control, io::ErrorKind::PermissionDenied);
    assert!(write(&control, "requested").is_err());
    assert_eq!(fixture.write_count(&control), 0);
    assert_eq!(applied_settings(), []);
    assert_eq!(stdfs::read_to_string(&control).unwrap(), "original");
    fixture.clear_io(&control);
    write(&control, "requested").unwrap();
    begin_settings_iteration();
    assert!(restore_unmanaged_settings().is_empty());
    assert_eq!(stdfs::read_to_string(control).unwrap(), "original");
  }

  #[test]
  fn restore_expands_frequency_bounds_before_contracting() {
    let range_changes = [((10, 20), (30, 40)), ((30, 40), (10, 20))];
    for ((original_min, original_max), (new_min, new_max)) in range_changes {
      let fixture = SystemFixture::new();
      let minimum = "/sys/test/scaling_min_freq";
      let maximum = "/sys/test/scaling_max_freq";
      fixture.write(minimum, original_min.to_string());
      fixture.write(maximum, original_max.to_string());
      fixture.enforce_bounds(minimum, maximum);
      let _settings = manage_settings();
      begin_settings_iteration();
      let writes = if new_min > original_max {
        [(maximum, new_max), (minimum, new_min)]
      } else {
        [(minimum, new_min), (maximum, new_max)]
      };
      for (path, value) in writes {
        write(path, &value.to_string()).unwrap();
      }
      begin_settings_iteration();
      assert!(restore_unmanaged_settings().is_empty());
      assert_eq!(read(minimum).unwrap(), Some(original_min.to_string()));
      assert_eq!(read(maximum).unwrap(), Some(original_max.to_string()));
      assert_eq!(applied_settings(), []);
    }
  }

  #[test]
  fn path_rebases_absolute_paths_into_the_test_root() {
    let root = PathBuf::from("/tmp/watt-test-root");
    let _root = set_system_root_for_tests(&root);

    assert_eq!(
      path("/sys/devices/system/cpu"),
      root.join("sys/devices/system/cpu")
    );
    assert_eq!(path("relative/path"), PathBuf::from("relative/path"));
    assert_eq!(
      path(root.join("sys/devices/system/cpu")),
      root.join("sys/devices/system/cpu")
    );
  }

  #[test]
  fn restore_requires_an_unmanaged_setting_watt_still_owns() {
    let fixture = SystemFixture::new();
    let root = fixture.path("/sys/devices/test");
    let setting = root.join("setting");
    fixture.write(&setting, "original");
    let _settings = manage_settings();

    begin_settings_iteration();
    write(&setting, "watt").unwrap();
    observe(&setting, "watt");
    let applied = applied_settings();
    assert_eq!(applied.len(), 1);
    assert_eq!(applied[0].requested, "watt");
    assert!(applied[0].is_verified());
    begin_settings_iteration();
    keep_setting(&setting, "watt");
    assert!(restore_unmanaged_settings().is_empty());
    assert_eq!(stdfs::read_to_string(&setting).unwrap(), "watt");

    begin_settings_iteration();
    assert!(restore_unmanaged_settings().is_empty());
    assert_eq!(stdfs::read_to_string(&setting).unwrap(), "original");

    begin_settings_iteration();
    write(&setting, "watt").unwrap();
    stdfs::write(&setting, "external").unwrap();
    begin_settings_iteration();
    assert!(restore_unmanaged_settings().is_empty());
    assert_eq!(stdfs::read_to_string(&setting).unwrap(), "external");

    begin_settings_iteration();
    write(&setting, "watt").unwrap();
    retire_settings_under(&root);
    begin_settings_iteration();
    assert!(restore_unmanaged_settings().is_empty());
    assert_eq!(stdfs::read_to_string(&setting).unwrap(), "watt");
  }

  #[test]
  #[should_panic(expected = "refusing to resolve host path '/sys/kernel'")]
  fn absolute_system_path_without_test_root_panics() {
    exists("/sys/kernel");
  }

  #[test]
  fn verification_reports_frequency_mismatches_as_clamping() {
    let setting = AppliedSetting {
      path:          PathBuf::from("/sys/cpu/scaling_min_freq"),
      requested:     "1000".into(),
      observed:      Some("900".into()),
      readback_kind: ReadbackKind::Ordinary,
      rule:          None,
    };
    assert_eq!(setting.verification(), "clamped");

    let setting = AppliedSetting {
      path: PathBuf::from("/sys/cpu/scaling_governor"),
      ..setting
    };
    assert_eq!(setting.verification(), "mismatch");
  }

  #[test]
  fn ordinary_readbacks_and_writes_clear_translation() {
    let fixture = SystemFixture::new();
    let path = "/sys/energy_performance_preference";
    fixture.write(path, "balance_power");
    let _settings = manage_settings();
    begin_settings_iteration();
    write(path, "123").unwrap();
    observe_translation(path, "performance");
    let applied = applied_settings().remove(0);
    assert_eq!(applied.verification(), "translated");
    assert!(!applied.is_verified());
    observe(path, "unexpected");
    assert_eq!(applied_settings()[0].verification(), "mismatch");
    observe_translation(path, "performance");
    write(path, "124").unwrap();
    assert_eq!(applied_settings()[0].verification(), "unverified");
  }

  #[test]
  fn restore_ignores_readback_from_an_older_write() {
    let fixture = SystemFixture::new();
    fixture.write("/sys/setting", "original");
    let _settings = manage_settings();
    begin_settings_iteration();
    write("/sys/setting", "first").unwrap();
    observe("/sys/setting", "first");
    write("/sys/setting", "second").unwrap();
    assert!(applied_settings()[0].observed.is_none());

    fixture.write("/sys/setting", "first");
    begin_settings_iteration();
    assert!(restore_unmanaged_settings().is_empty());
    assert_eq!(read("/sys/setting").unwrap().as_deref(), Some("first"));
  }

  #[test]
  fn restore_retries_failures_without_blocking_other_settings() {
    for (result, remaining) in [
      (Err(io::ErrorKind::PermissionDenied), "watt"),
      (Ok("clamped"), "clamped"),
    ] {
      let fixture = SystemFixture::new();
      fixture.write("/sys/first", "original");
      fixture.write("/sys/second", "original");
      let _settings = manage_settings();
      begin_settings_iteration();
      write("/sys/first", "watt").unwrap();
      write("/sys/second", "watt").unwrap();
      fixture.write_result("/sys/first", result);

      begin_settings_iteration();
      let failures = restore_unmanaged_settings();
      assert_eq!(failures.len(), 1);
      assert_eq!(failures[0].path, fixture.path("/sys/first"));
      assert_eq!(read("/sys/first").unwrap().as_deref(), Some(remaining));
      assert_eq!(read("/sys/second").unwrap().as_deref(), Some("original"));

      fixture.clear_io("/sys/first");
      assert!(restore_unmanaged_settings().is_empty());
      assert_eq!(read("/sys/first").unwrap().as_deref(), Some("original"));
      assert_eq!(applied_settings(), []);
    }
  }
}
