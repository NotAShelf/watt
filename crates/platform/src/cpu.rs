use std::{
  cell::{
    OnceCell,
    RefCell,
  },
  collections::HashMap,
  fmt,
  fs::{
    File,
    OpenOptions,
  },
  hash,
  io::Write,
  mem,
  path::{
    Path,
    PathBuf,
  },
  sync::Arc,
};

use misstep::{
  OptionExt as _,
  ResultExt as _,
  bail,
  report,
};
use yansi::Paint as _;

use crate::fs;

mod boost;
pub use boost::BoostCapabilities;
pub mod frequency;
pub mod policy;

use frequency::Frequency;
use policy::Policy;

pub(crate) const EPP_ATTRIBUTE: &str = "energy_performance_preference";

pub(crate) fn is_dynamic_epp_readback(value: &str) -> bool {
  matches!(
    value
      .strip_prefix("dynamic(profile:")
      .and_then(|profile| profile.strip_suffix(')')),
    Some("performance" | "balance_performance" | "balance_power" | "power")
  )
}

#[derive(Default, Debug, Clone, PartialEq)]
struct CpuScanCache {
  policies: RefCell<HashMap<PathBuf, Arc<Policy>>>,
  stat:     OnceCell<HashMap<u32, CpuStat>>,
  info:     OnceCell<HashMap<u32, Arc<HashMap<String, String>>>>,
}

impl CpuScanCache {
  fn policy(&self, number: u32) -> misstep::Result<Option<Arc<Policy>>> {
    let Some(path) =
      fs::canonicalize(format!("/sys/devices/system/cpu/cpu{number}/cpufreq"))?
    else {
      return Ok(None);
    };
    let mut policies = self.policies.borrow_mut();
    if let Some(policy) = policies.get(&path) {
      return Ok(Some(Arc::clone(policy)));
    }
    let policy = Arc::new(Policy::scan(path.clone(), number)?);
    policies.insert(path, Arc::clone(&policy));
    Ok(Some(policy))
  }
}

fn once_cell_try_init<'a, T>(
  cell: &'a OnceCell<T>,
  label: &str,
  init: impl FnOnce() -> misstep::Result<T>,
) -> misstep::Result<&'a T> {
  if let Some(value) = cell.get() {
    return Ok(value);
  }
  cell
    .set(init()?)
    .map_err(|_| report!("failed to initialize {label} cache"))?;
  cell
    .get()
    .with_context(|| format!("{label} cache was not initialized"))
}

fn parse_cpu_info(content: &str) -> HashMap<u32, Arc<HashMap<String, String>>> {
  let mut info = HashMap::new();
  let mut current_number = None;
  let mut current_data = HashMap::new();

  let fields = content.lines().filter_map(|line| line.split_once(':'));
  for (key, value) in fields {
    let key = key.trim();
    let value = value.trim();
    if key != "processor" {
      current_data.insert(key.to_owned(), value.to_owned());
      continue;
    }

    // Without a valid processor number, keep the fields for the next record.
    if let Some(number) = current_number {
      info.insert(number, Arc::new(mem::take(&mut current_data)));
    }
    current_number = value.parse::<u32>().ok();
  }

  if let Some(number) = current_number {
    info.insert(number, Arc::new(current_data));
  }
  info
}

#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct CpuStat {
  pub user:    u64,
  pub nice:    u64,
  pub system:  u64,
  pub idle:    u64,
  pub iowait:  u64,
  pub irq:     u64,
  pub softirq: u64,
  pub steal:   u64,
}

impl CpuStat {
  #[must_use]
  pub const fn total(&self) -> u64 {
    self.user
      + self.nice
      + self.system
      + self.idle
      + self.iowait
      + self.irq
      + self.softirq
      + self.steal
  }

  #[must_use]
  pub const fn idle(&self) -> u64 {
    self.idle + self.iowait
  }

  /// Calculates usage based on delta between this stat and a previous stat.
  /// This gives the current CPU usage percentage over the time interval.
  #[must_use]
  #[expect(
    clippy::cast_precision_loss,
    reason = "CPU tick deltas are u64 and usage is an approximate ratio"
  )]
  pub fn usage_delta(&self, previous: &Self) -> f64 {
    let total_delta = self.total().saturating_sub(previous.total()) as f64;
    let idle_delta = self.idle().saturating_sub(previous.idle()) as f64;

    if total_delta == 0.0 {
      return 0.0;
    }

    1.0 - idle_delta / total_delta
  }
}

#[derive(Default, Debug, Clone)]
pub struct Cpu {
  pub number: u32,

  /// Whether Linux has taken this logical CPU out of scheduling.
  pub is_offline: bool,

  /// Shared cpufreq policy, when the CPU exposes frequency controls.
  pub policy: Option<Arc<Policy>>,

  pub has_cpufreq:       bool,
  pub frequency_control: bool,

  pub available_governors: Vec<String>,
  pub governor:            Option<String>,

  pub frequency:         Option<Frequency>,
  pub frequency_minimum: Option<Frequency>,
  pub frequency_maximum: Option<Frequency>,

  pub available_epps: Vec<String>,
  pub epp:            Option<String>,

  pub available_epbs: Vec<String>,
  pub epb:            Option<String>,

  pub stat:          CpuStat,
  /// Previous stat reading for calculating current usage.
  pub previous_stat: Option<CpuStat>,
  pub info:          Option<Arc<HashMap<String, String>>>,
}

impl PartialEq for Cpu {
  fn eq(&self, other: &Self) -> bool {
    self.number == other.number
  }
}

impl Eq for Cpu {}

impl hash::Hash for Cpu {
  fn hash<H: hash::Hasher>(&self, state: &mut H) {
    self.number.hash(state);
  }
}

impl fmt::Display for Cpu {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    let number = self.number.cyan();

    write!(f, "CPU {number}")
  }
}

/// Discovered CPUs and failures from CPUs that could not be scanned.
pub type CpuInventory = fs::Inventory<Cpu>;

impl CpuInventory {
  /// Reads CPU capabilities and telemetry without changing hardware settings.
  ///
  /// # Errors
  ///
  /// Returns an error if discovery fails or every CPU scan fails.
  pub fn scan() -> misstep::Result<Self> {
    const PATH: &str = "/sys/devices/system/cpu";

    log::trace!("detecting CPUs...");

    let mut numbers = Vec::new();

    log::debug!("scanning CPU entries in {PATH}");

    let entries = fs::read_dir(PATH).context("failed to read CPU entries")?;
    if let Some(entries) = entries {
      for entry in entries {
        let entry =
          entry.with_context(|| format!("failed to read entry of '{PATH}'"))?;

        let entry_file_name = entry.file_name();

        let Some(number) = entry_file_name
          .to_str()
          .and_then(|name| name.strip_prefix("cpu"))
          .and_then(|number| number.parse().ok())
        else {
          continue;
        };

        numbers.push(number);
      }
    } else {
      // Fall back only when sysfs is unavailable. An empty CPU directory can
      // legitimately occur while every CPU is offline during hotplug.
      log::warn!("no CPUs found in sysfs, using logical CPU count fallback");
      #[expect(
        clippy::cast_possible_truncation,
        reason = "Linux's logical CPU count fits in u32"
      )]
      let logical_cpus = num_cpus::get() as u32;
      numbers.extend(0..logical_cpus);
    }

    let cache = CpuScanCache::default();
    let mut devices = Vec::new();
    let mut failures = Vec::new();
    for number in numbers {
      let mut cpu = Cpu {
        number,
        ..Cpu::default()
      };
      match cpu.scan(&cache) {
        Ok(()) => devices.push(cpu),
        Err(error) => failures.push(format!("cpu{number}: {error}")),
      }
    }

    if devices.is_empty() && !failures.is_empty() {
      bail!("all CPU scans failed: {}", failures.join("; "));
    }

    log::trace!("detected {len} CPUs", len = devices.len());

    Ok(Self { devices, failures })
  }
}

impl Cpu {
  /// Returns current CPU usage based on delta from previous reading.
  /// Returns 0.0 on first reading when no previous stat is available.
  #[must_use]
  pub fn current_usage(&self) -> f64 {
    self
      .previous_stat
      .as_ref()
      .map_or(0.0, |prev| self.stat.usage_delta(prev))
  }

  /// Get all CPUs, logging failures from partial discovery.
  ///
  /// # Errors
  ///
  /// Returns an error if discovery fails or every CPU scan fails.
  pub fn all() -> misstep::Result<Vec<Self>> {
    CpuInventory::scan()?.into_devices("CPU")
  }

  fn scan(&mut self, cache: &CpuScanCache) -> misstep::Result<()> {
    log::debug!("scanning CPU {number}", number = self.number);

    let number = self.number;

    if !fs::exists(format!("/sys/devices/system/cpu/cpu{number}")) {
      bail!("{self} does not exist");
    }

    self.is_offline = match fs::read(self.online_path())?.as_deref() {
      Some("0") => true,
      Some("1") | None => false,
      Some(value) => bail!("unexpected online state '{value}' for {self}"),
    };
    // Offline CPUs are still selectable, but have no /proc/stat entry.
    if self.is_offline {
      return Ok(());
    }

    self.policy = cache.policy(number)?;
    self.has_cpufreq = self.policy.is_some();
    self.frequency_control = [
      "scaling_min_freq",
      "scaling_max_freq",
      "cpuinfo_min_freq",
      "cpuinfo_max_freq",
    ]
    .iter()
    .all(|name| fs::exists(self.cpufreq_path(name)));

    log::trace!(
      "CPU {number} has cpufreq: {has_cpufreq}",
      number = self.number,
      has_cpufreq = self.has_cpufreq
    );

    if self.has_cpufreq {
      self.scan_governor()?;
      self.scan_frequency()?;
      self.scan_epp()?;
    }
    self.scan_epb()?;

    self.scan_stat(cache)?;
    self.scan_info(cache)?;
    self.remember_online_policy();

    Ok(())
  }

  /// Returns the Linux hotplug control path, which may not exist.
  #[must_use]
  pub fn online_path(&self) -> PathBuf {
    PathBuf::from(format!("/sys/devices/system/cpu/cpu{}/online", self.number))
  }

  /// Changes the logical CPU's online state and verifies the readback.
  ///
  /// # Errors
  /// Returns an error if hotplug is unavailable or the kernel rejects the
  /// change.
  pub fn set_online(&self, online: bool) -> misstep::Result<()> {
    let path = self.online_path();
    if fs::known_missing(&path) {
      bail!("hotplug control is unavailable for {self}");
    }
    let result = fs::write_verified(
      path,
      if online { "1" } else { "0" },
      "CPU online state",
    );
    self.remember_online_policy();
    result
  }

  fn remember_online_policy(&self) {
    if let Some(policy) = &self.policy {
      fs::remember_cpu_policy(self.online_path(), &policy.path);
    }
  }

  pub(crate) fn cpufreq_path(&self, attribute: &str) -> PathBuf {
    self.policy.as_ref().map_or_else(
      || {
        fs::path(format!(
          "/sys/devices/system/cpu/cpu{number}/cpufreq/{attribute}",
          number = self.number,
        ))
      },
      |policy| policy.path.join(attribute),
    )
  }

  fn scan_cpufreq_control(
    &self,
    current_attr: &str,
    available_attr: &str,
    label: &str,
    available_label: &str,
  ) -> misstep::Result<(Option<String>, Vec<String>)> {
    let current = fs::read(self.cpufreq_path(current_attr))
      .with_context(|| format!("failed to read {self} {label}"))?;
    let available = if current.is_some() {
      fs::read(self.cpufreq_path(available_attr))
        .with_context(|| format!("failed to read {self} {available_label}"))?
        .as_deref()
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_owned)
        .collect()
    } else {
      Vec::new()
    };
    Ok((current, available))
  }

  fn scan_governor(&mut self) -> misstep::Result<()> {
    log::trace!("scanning governor for CPU {number}", number = self.number);
    (self.governor, self.available_governors) = self.scan_cpufreq_control(
      "scaling_governor",
      "scaling_available_governors",
      "scaling governor",
      "available governors",
    )?;
    Ok(())
  }

  fn scan_epp(&mut self) -> misstep::Result<()> {
    log::trace!("scanning EPP for CPU {number}", number = self.number);
    (self.epp, self.available_epps) = self.scan_cpufreq_control(
      "energy_performance_preference",
      "energy_performance_available_preferences",
      "EPP",
      "available EPPs",
    )?;
    Ok(())
  }

  fn scan_epb(&mut self) -> misstep::Result<()> {
    log::trace!("scanning EPB for CPU {number}", number = self.number);

    let Self { number, .. } = self;

    self.epb = fs::read(format!(
      "/sys/devices/system/cpu/cpu{number}/power/energy_perf_bias"
    ))
    .with_context(|| format!("failed to read {self} EPB"))?;

    if self.epb.is_some() {
      let levels = [
        "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12",
        "13", "14", "15",
      ];
      let names = [
        "performance",
        "balance-performance",
        "normal",
        "balance-power",
        "power",
      ];
      self.available_epbs =
        levels.into_iter().chain(names).map(str::to_owned).collect();
    }

    Ok(())
  }

  fn scan_stat(&mut self, cache: &CpuScanCache) -> misstep::Result<()> {
    log::trace!("scanning stat for CPU {number}", number = self.number);

    let stat = once_cell_try_init(&cache.stat, "CPU stat", || {
      let content = fs::read("/proc/stat")
        .context("failed to read CPU stat")?
        .context("/proc/stat does not exist")?;
      Ok(HashMap::from_iter(content.lines().skip(1).filter_map(
        |line| {
          let mut parts = line.strip_prefix("cpu")?.split_whitespace();
          let number = parts.next()?.parse().ok()?;
          let stat = CpuStat {
            user:    parts.next()?.parse().ok()?,
            nice:    parts.next()?.parse().ok()?,
            system:  parts.next()?.parse().ok()?,
            idle:    parts.next()?.parse().ok()?,
            iowait:  parts.next()?.parse().ok()?,
            irq:     parts.next()?.parse().ok()?,
            softirq: parts.next()?.parse().ok()?,
            steal:   parts.next()?.parse().ok()?,
          };
          Some((number, stat))
        },
      )))
    })?;

    self.previous_stat = Some(self.stat.clone());

    self.stat = stat
      .get(&self.number)
      .with_context(|| format!("failed to get stat of {self}"))?
      .clone();

    Ok(())
  }

  fn scan_info(&mut self, cache: &CpuScanCache) -> misstep::Result<()> {
    log::trace!("scanning info for CPU {number}", number = self.number);

    let info = once_cell_try_init(&cache.info, "CPU info", || {
      let content = fs::read("/proc/cpuinfo")
        .context("failed to read CPU info")?
        .context("/proc/cpuinfo does not exist")?;
      Ok(parse_cpu_info(&content))
    })?;

    self.info = info.get(&self.number).cloned();

    Ok(())
  }

  fn validate_available(
    &self,
    label: &str,
    plural: &str,
    value: &str,
    available: &[String],
  ) -> misstep::Result<()> {
    if !available.iter().any(|candidate| candidate == value) {
      bail!(
        "{label} '{value}' is not available for {self}. available {plural}: {}",
        available.join(", "),
      );
    }
    Ok(())
  }

  /// Sets the scaling governor for this CPU's frequency policy.
  ///
  /// # Errors
  ///
  /// Returns an error if the governor is unavailable, the control cannot be
  /// accessed, or the kernel does not retain the requested value.
  pub fn set_governor(&mut self, governor: &str) -> misstep::Result<()> {
    self.validate_available(
      "governor",
      "governors",
      governor,
      &self.available_governors,
    )?;
    let path = self.cpufreq_path("scaling_governor");

    fs::write_verified(&path, governor, "CPU governor").with_context(|| {
      format!(
        "this probably means that {self} doesn't exist or doesn't support \
         changing governors"
      )
    })?;

    self.governor = Some(governor.to_owned());

    log::trace!(
      "CPU {number} governor set to {governor}",
      number = self.number
    );

    Ok(())
  }

  /// Sets this CPU's energy performance preference (EPP).
  ///
  /// # Errors
  ///
  /// Returns an error if [`Self::validate_epp`] rejects the value, the control
  /// cannot be accessed, or readback does not match the requested value or a
  /// supported driver translation.
  pub fn set_epp(&mut self, epp: &str) -> misstep::Result<()> {
    self.validate_epp(epp)?;
    let numeric = epp.parse::<u8>().ok().map(|value| value.to_string());
    let epp = numeric.as_deref().unwrap_or(epp);
    let path = self.cpufreq_path(EPP_ATTRIBUTE);

    let observed = Self::write_preference(&path, epp, "CPU EPP", |observed| {
      self.accepts_epp_translation(epp, observed)
    })
    .with_context(|| {
      format!(
        "this probably means that {self} doesn't exist or doesn't support \
         changing EPP"
      )
    })?;

    self.epp = Some(observed);

    log::trace!("CPU {number} EPP set to {epp}", number = self.number);

    Ok(())
  }

  fn write_preference(
    path: &Path,
    requested: &str,
    label: &str,
    accepts_translation: impl FnOnce(&str) -> bool,
  ) -> misstep::Result<String> {
    let current = fs::read(path)?
      .with_context(|| format!("{label} control is unavailable"))?;
    if current == requested {
      fs::keep_setting(path, &current);
      return Ok(current);
    }

    fs::write(path, requested)?;
    let observed = fs::read(path)?
      .with_context(|| format!("{label} disappeared after it was written"))?;
    if observed == requested {
      fs::observe(path, &observed);
      return Ok(observed);
    }
    if accepts_translation(&observed) {
      fs::observe_translation(path, &observed);
      return Ok(observed);
    }
    fs::observe(path, &observed);
    bail!("{label} did not retain '{requested}'; observed '{observed}'");
  }

  /// `intel_pstate` reports a preference name instead of the raw EPP only when
  /// the raw value equals that preference. The `balance_performance` value is
  /// model-specific, so it may stand for any value without a fixed name.
  fn accepts_epp_translation(&self, requested: &str, observed: &str) -> bool {
    let driver = self
      .policy
      .as_ref()
      .and_then(|policy| policy.driver.as_deref());
    let intel = matches!(driver, Some("intel_pstate" | "intel_cpufreq"));
    if requested == "dynamic" && driver == Some("amd-pstate-epp") {
      return is_dynamic_epp_readback(observed);
    }
    if requested == "default" && (intel || driver == Some("amd-pstate-epp")) {
      // The driver selects the default; it reports the resulting EPP, not
      // the write token.
      return observed.parse::<u8>().is_ok()
        || (matches!(
          observed,
          "performance" | "balance_performance" | "balance_power" | "power"
        ) && self.available_epps.iter().any(|value| value == observed));
    }

    let Ok(requested) = requested.parse::<u8>() else {
      return false;
    };
    let matches = match observed {
      "performance" => requested == 0,
      "balance_power" => requested == 192,
      "power" => requested == 255,
      "balance_performance" => !matches!(requested, 0 | 192 | 255),
      _ => false,
    };
    matches
      && intel
      && self.available_epps.iter().any(|value| value == observed)
  }

  /// Checks whether this CPU accepts the requested EPP.
  ///
  /// # Errors
  ///
  /// Returns an error if the preference name is unavailable, or if a numeric
  /// preference is outside `0..=255` or lacks a supported P-State EPP control.
  pub fn validate_epp(&self, epp: &str) -> misstep::Result<()> {
    if let Ok(value) = epp.parse::<u16>() {
      let supported = self.policy.as_ref().is_some_and(|policy| {
        matches!(
          policy.driver.as_deref(),
          Some("intel_pstate" | "intel_cpufreq" | "amd-pstate-epp")
        )
      });
      if u8::try_from(value).is_ok() && supported && self.epp.is_some() {
        return Ok(());
      }
      bail!(
        "numeric EPP requires a supported P-State EPP interface and a value \
         in 0..=255"
      );
    }
    self.validate_available(
      "EPP value",
      "EPP values",
      epp,
      &self.available_epps,
    )
  }

  /// Sets this CPU's energy performance bias (EPB).
  ///
  /// # Errors
  ///
  /// Returns an error if the bias is unavailable, the control cannot be
  /// accessed, or the kernel does not retain the requested value.
  pub fn set_epb(&mut self, epb: &str) -> misstep::Result<()> {
    self.validate_available(
      "EPB value",
      "EPB values",
      epb,
      &self.available_epbs,
    )?;
    let number = self.number;
    let path =
      format!("/sys/devices/system/cpu/cpu{number}/power/energy_perf_bias");
    let path = Path::new(&path);

    let observed = Self::write_preference(path, epb, "CPU EPB", |observed| {
      // The kernel always reports a number and selects 6 or 7 for "normal"
      // according to the CPU model.
      matches!(
        (epb, observed),
        ("performance", "0")
          | ("balance-performance", "4")
          | ("normal", "6" | "7")
          | ("balance-power", "8")
          | ("power", "15")
      )
    })
    .with_context(|| format!("failed to set EPB for {self}"))?;

    self.epb = Some(observed);

    log::trace!("CPU {number} EPB set to {epb}", number = self.number);

    Ok(())
  }

  /// Sets this CPU's `PM QoS` resume latency in microseconds.
  ///
  /// # Errors
  ///
  /// Returns an error if the control is missing, cannot be accessed, or does
  /// not retain the requested value.
  pub fn set_pm_qos_resume_latency_us(
    &self,
    latency: &str,
  ) -> misstep::Result<()> {
    let number = self.number;
    let path = format!(
      "/sys/devices/system/cpu/cpu{number}/power/pm_qos_resume_latency_us"
    );
    if !fs::exists(&path) {
      bail!("PM QoS resume latency is not available for {self}");
    }

    fs::write_verified(&path, latency, "CPU PM QoS resume latency")
      .with_context(|| {
        format!(
          "this probably means that {self} doesn't exist or doesn't support \
           changing PM QoS resume latency"
        )
      })?;

    log::trace!(
      "CPU {number} PM QoS resume latency set to {latency} us",
      number = self.number,
    );

    Ok(())
  }

  fn set_pstate_performance_percent(
    file: &str,
    bound: &str,
    percent: u8,
  ) -> misstep::Result<()> {
    fs::write_verified(
      format!("/sys/devices/system/cpu/intel_pstate/{file}"),
      &percent.to_string(),
      &format!("Intel P-State {bound} performance"),
    )
    .with_context(|| {
      format!("failed to set Intel P-State {bound} performance percent")
    })?;

    log::trace!("Intel P-State {bound} performance set to {percent}%");
    Ok(())
  }

  /// Sets the system-wide minimum Intel P-State performance percentage.
  ///
  /// # Errors
  ///
  /// Returns an error if the control cannot be accessed or does not retain
  /// the requested percentage.
  pub fn set_pstate_min_performance_percent(
    percent: u8,
  ) -> misstep::Result<()> {
    Self::set_pstate_performance_percent("min_perf_pct", "minimum", percent)
  }

  /// Sets the system-wide maximum Intel P-State performance percentage.
  ///
  /// # Errors
  ///
  /// Returns an error if the control cannot be accessed or does not retain
  /// the requested percentage.
  pub fn set_pstate_max_performance_percent(
    percent: u8,
  ) -> misstep::Result<()> {
    Self::set_pstate_performance_percent("max_perf_pct", "maximum", percent)
  }

  /// Sets CPU boost through the global control or the selected policy controls.
  ///
  /// # Errors
  ///
  /// Returns an error if no boost control is available or any selected
  /// control cannot be accessed or does not retain the requested state.
  /// Other selected controls may still have been updated.
  pub fn set_turbo<'a>(
    on: bool,
    cpus: impl Iterator<Item = &'a Self>,
  ) -> misstep::Result<()> {
    BoostCapabilities::discover(cpus)
      .context("no supported CPU boost control mechanism found")?
      .write(on)
  }

  /// Reports whether boost is enabled on all selected controls, or returns
  /// `None` if no boost control is available.
  ///
  /// # Errors
  ///
  /// Returns an error if a selected boost control cannot be read or contains
  /// a value other than `0` or `1`.
  pub fn turbo<'a>(
    cpus: impl Iterator<Item = &'a Self>,
  ) -> misstep::Result<Option<bool>> {
    BoostCapabilities::discover(cpus)
      .map(|boost| boost.read())
      .transpose()
  }
}

#[derive(Default, Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct Delta {
  pub online:                        Option<fs::Setting<bool>>,
  pub governor:                      Option<fs::Setting<String>>,
  pub energy_performance_preference: Option<fs::Setting<String>>,
  pub energy_perf_bias:              Option<fs::Setting<String>>,
  pub frequency_minimum:             Option<fs::Setting<Frequency>>,
  pub frequency_maximum:             Option<fs::Setting<Frequency>>,
  pub pm_qos_resume_latency_us:      Option<fs::Setting<String>>,
}

fs::impl_delta!(Delta {
  online,
  governor,
  energy_performance_preference,
  energy_perf_bias,
  frequency_minimum,
  frequency_maximum,
  pm_qos_resume_latency_us,
});

impl Delta {
  pub fn policy_settings(&self) -> Self {
    Self {
      governor: self.governor.clone(),
      energy_performance_preference: self.energy_performance_preference.clone(),
      frequency_minimum: self.frequency_minimum.clone(),
      frequency_maximum: self.frequency_maximum.clone(),
      ..Self::default()
    }
  }

  pub fn cpu_settings(&self) -> Self {
    Self {
      online: self.online.clone(),
      energy_perf_bias: self.energy_perf_bias.clone(),
      pm_qos_resume_latency_us: self.pm_qos_resume_latency_us.clone(),
      ..Self::default()
    }
  }

  /// Applies the configured settings to this CPU and its frequency policy.
  ///
  /// # Errors
  ///
  /// Reports failures for invalid or unsupported settings, including invalid
  /// frequency bounds, and controls that cannot be updated or verified.
  /// Other settings may still have been applied.
  pub fn apply(&self, cpu: &mut Cpu) -> misstep::Result<()> {
    combine_failures([
      self
        .governor
        .as_ref()
        .map(|setting| setting.apply(|governor| cpu.set_governor(governor))),
      self
        .energy_performance_preference
        .as_ref()
        .map(|setting| setting.apply(|epp| cpu.set_epp(epp))),
      self
        .energy_perf_bias
        .as_ref()
        .map(|setting| setting.apply(|epb| cpu.set_epb(epb))),
      cpu
        .frequency_transition(
          self.frequency_minimum.as_ref(),
          self.frequency_maximum.as_ref(),
        )
        .transpose()
        .map(|transition| {
          transition
            .and_then(|transition| cpu.apply_frequency_transition(transition))
        }),
      self.pm_qos_resume_latency_us.as_ref().map(|setting| {
        setting.apply(|latency| cpu.set_pm_qos_resume_latency_us(latency))
      }),
      self
        .online
        .as_ref()
        .map(|setting| setting.apply(|online| cpu.set_online(*online))),
    ])
  }
}

#[derive(Default, Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct GlobalDelta {
  pub turbo:                          Option<fs::Setting<bool>>,
  pub pstate_min_performance_percent: Option<fs::Setting<u8>>,
  pub pstate_max_performance_percent: Option<fs::Setting<u8>>,
  pub dma_latency_us:                 Option<i32>,
}

fs::impl_delta!(GlobalDelta {
  turbo,
  pstate_min_performance_percent,
  pstate_max_performance_percent;
  plain: [dma_latency_us]
});

impl GlobalDelta {
  /// Applies system-wide Intel P-State, boost, and CPU DMA latency settings.
  ///
  /// # Errors
  ///
  /// Reports failures from unavailable controls or settings that cannot be
  /// applied. Other settings may still have been applied.
  pub fn apply<'a>(
    &self,
    cpus: impl Iterator<Item = &'a Cpu>,
    dma_latency: &mut DmaLatency,
  ) -> misstep::Result<()> {
    combine_failures([
      self.pstate_min_performance_percent.as_ref().map(|setting| {
        setting
          .apply(|&percent| Cpu::set_pstate_min_performance_percent(percent))
      }),
      self.pstate_max_performance_percent.as_ref().map(|setting| {
        setting
          .apply(|&percent| Cpu::set_pstate_max_performance_percent(percent))
      }),
      self
        .turbo
        .as_ref()
        .map(|setting| setting.apply(|&turbo| Cpu::set_turbo(turbo, cpus))),
      Some(dma_latency.apply(self.dma_latency_us)),
    ])
  }
}

fn combine_failures(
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

#[derive(Default, Debug)]
pub struct DmaLatency {
  current: Option<i32>,
  file:    Option<File>,
}

impl DmaLatency {
  /// Holds a CPU DMA latency request in microseconds, or releases it with
  /// `None`.
  ///
  /// # Errors
  ///
  /// Returns an error if `/dev/cpu_dma_latency` cannot be opened or written.
  /// An existing request remains active on failure.
  pub fn apply(&mut self, latency_us: Option<i32>) -> misstep::Result<()> {
    if self.current == latency_us {
      return Ok(());
    }

    if let Some(latency_us) = latency_us {
      let mut file = OpenOptions::new()
        .write(true)
        .open(fs::path("/dev/cpu_dma_latency"))
        .context("failed to open /dev/cpu_dma_latency")?;

      file
        .write_all(&latency_us.to_ne_bytes())
        .context("failed to write CPU DMA latency request")?;

      self.file = Some(file);
      self.current = Some(latency_us);
      log::info!("CPU DMA latency request set to {latency_us} us");
    } else {
      self.file = None;
      self.current = None;
      log::info!("CPU DMA latency request released");
    }

    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use std::{
    fs as stdfs,
    io::{
      Error,
      ErrorKind,
    },
    iter,
    path::PathBuf,
    sync::Arc,
  };

  use super::{
    Cpu,
    CpuInventory,
    Delta,
    DmaLatency,
    Frequency,
    GlobalDelta,
    parse_cpu_info,
  };
  use crate::{
    fs,
    test_support::SystemFixture,
  };

  fn setup_single_cpu_epp(fixture: &SystemFixture, driver: &str) -> PathBuf {
    let policy = fixture.policy(0, &[0], driver);
    fixture.cpu_telemetry(&[0]);
    policy.join("energy_performance_preference")
  }

  fn is_permission_denied(error: &misstep::Report) -> bool {
    error.chain().any(|cause| {
      cause
        .downcast_ref::<Error>()
        .is_some_and(|error| error.kind() == ErrorKind::PermissionDenied)
    })
  }

  #[test]
  fn cpu_info_keeps_unassigned_fields_until_a_valid_processor() {
    let info = parse_cpu_info(
      "version : global
processor : invalid
model : first
processor : 0
vendor : first vendor
processor : invalid
model : second
processor : 1
vendor : second vendor",
    );

    assert_eq!(info[&0]["version"], "global");
    assert_eq!(info[&0]["model"], "first");
    assert_eq!(info[&0]["vendor"], "first vendor");
    assert_eq!(info[&1]["model"], "second");
    assert_eq!(info[&1]["vendor"], "second vendor");
  }

  #[test]
  fn epb_remains_available_without_cpufreq() {
    let fixture = SystemFixture::new();
    fixture.cpu_telemetry(&[0]);
    let epb = "/sys/devices/system/cpu/cpu0/power/energy_perf_bias";
    fixture.write(epb, "6");
    let mut cpu = Cpu::all().unwrap().remove(0);
    assert!(cpu.policy.is_none());
    assert_eq!(cpu.epb.as_deref(), Some("6"));
    let delta = Delta {
      energy_perf_bias: Some("0".to_owned().into()),
      ..Delta::default()
    };
    delta.apply(&mut cpu).unwrap();
    assert_eq!(stdfs::read_to_string(fixture.path(epb)).unwrap(), "0");
    assert_eq!(cpu.epb.as_deref(), Some("0"));
  }

  #[test]
  fn epb_names_match_numeric_bias() {
    for (requested, observed, accepted) in [
      ("performance", "0", true),
      ("balance-performance", "4", true),
      ("normal", "6", true),
      ("normal", "7", true),
      ("balance-power", "8", true),
      ("power", "15", true),
      ("power", "3", false),
      ("normal", "8", false),
    ] {
      let fixture = SystemFixture::new();
      fixture.cpu_telemetry(&[0]);
      let path = "/sys/devices/system/cpu/cpu0/power/energy_perf_bias";
      fixture.write(path, "10");
      let mut cpu = Cpu::all().unwrap().remove(0);
      let _managed = fs::manage_settings();
      fs::begin_settings_iteration();
      fixture.write_result(path, Ok(observed));

      assert_eq!(cpu.set_epb(requested).is_ok(), accepted);
      let applied = fs::applied_settings().remove(0);
      assert_eq!(applied.requested, requested);
      assert_eq!(applied.observed.as_deref(), Some(observed));
      if accepted {
        assert_eq!(applied.verification(), "translated");
        assert_eq!(cpu.epb.as_deref(), Some(observed));
      } else {
        assert_eq!(applied.verification(), "mismatch");
        assert_eq!(cpu.epb.as_deref(), Some("10"));
      }

      fixture.clear_io(path);
      fs::begin_settings_iteration();
      assert!(fs::restore_unmanaged_settings().is_empty());
      assert_eq!(fs::read(path).unwrap().as_deref(), Some("10"));
    }
  }

  #[test]
  fn scans_and_applies_cpu_controls_in_a_virtual_system_tree() {
    for (driver, epp) in [
      ("intel_pstate", Some("power")),
      ("amd-pstate-epp", Some("power")),
      ("acpi-cpufreq", None),
    ] {
      let fixture = SystemFixture::new();
      let policy = fixture.policy(0, &[0, 1], driver);
      fixture.cpu_telemetry(&[0, 1]);

      let mut cpus = Cpu::all().unwrap();
      assert_eq!(cpus.len(), 2);
      let cpu = cpus.iter_mut().find(|cpu| cpu.number == 0).unwrap();

      Delta {
        governor: Some("performance".to_owned().into()),
        energy_performance_preference: epp.map(|value| value.to_owned().into()),
        frequency_minimum: Some(Frequency::from_khz(1_000_000).unwrap().into()),
        ..Delta::default()
      }
      .apply(cpu)
      .unwrap();

      for cpu in Cpu::all().unwrap() {
        assert_eq!(cpu.governor.as_deref(), Some("performance"));
        assert_eq!(cpu.epp.as_deref(), epp);
        assert_eq!(cpu.frequency.unwrap().as_khz(), 1_500_000);
      }
      assert_eq!(
        stdfs::read_to_string(policy.join("scaling_min_freq")).unwrap(),
        "1000000"
      );
    }
  }

  #[test]
  fn inventory_keeps_valid_cpus_when_another_scan_fails() {
    let fixture = SystemFixture::new();
    let policy = fixture.policy(0, &[0], "acpi-cpufreq");
    fixture.policy(1, &[1], "acpi-cpufreq");
    fixture.cpu_telemetry(&[0, 1]);
    let governor_path = policy.join("scaling_governor");
    fixture.fail_read(&governor_path, ErrorKind::PermissionDenied);

    let inventory = CpuInventory::scan().unwrap();

    assert_eq!(inventory.devices.len(), 1);
    assert_eq!(inventory.devices[0].number, 1);
    assert_eq!(inventory.failures.len(), 1);
    assert!(inventory.failures[0].contains("cpu0"));
    assert!(inventory.failures[0].contains("governor"));
    assert_eq!(fixture.write_count(&governor_path), 0);
  }

  #[test]
  fn numeric_epp_requires_a_supported_interface() {
    for driver in ["intel_pstate", "amd-pstate-epp"] {
      let fixture = SystemFixture::new();
      let path = setup_single_cpu_epp(&fixture, driver);
      let mut cpu = Cpu::all().unwrap().remove(0);

      for (requested, written) in [("123", "123"), ("010", "10")] {
        cpu.set_epp(requested).unwrap();
        assert_eq!(stdfs::read_to_string(&path).unwrap(), written);
      }
      for bound in ["0", "255"] {
        cpu.set_epp(bound).unwrap();
        assert_eq!(cpu.epp.as_deref(), Some(bound));
      }
      assert!(cpu.set_epp("256").is_err());

      stdfs::remove_file(&path).unwrap();
      assert!(cpu.set_epp("123").is_err());
      assert!(!path.exists());
      let cpu = Cpu::all().unwrap().remove(0);
      assert!(cpu.validate_epp("123").is_err());
    }

    let mut cpu = Cpu::default();
    assert!(cpu.set_epp("123").is_err());
  }

  #[test]
  fn numeric_epp_translation_requires_the_matching_intel_pstate_name() {
    for (requested, observed, accepted) in [
      ("0", "performance", true),
      ("192", "balance_power", true),
      ("255", "power", true),
      ("128", "balance_performance", true),
      ("115", "balance_performance", true),
      ("255", "performance", false),
      ("0", "balance_performance", false),
      ("128", "power", false),
    ] {
      let fixture = SystemFixture::new();
      let path = setup_single_cpu_epp(&fixture, "intel_pstate");
      let mut cpu = Cpu::all().unwrap().remove(0);
      let _managed = fs::manage_settings();
      fs::begin_settings_iteration();
      fixture.write_result(&path, Ok(observed));

      assert_eq!(
        cpu.set_epp(requested).is_ok(),
        accepted,
        "{requested} read back as {observed}"
      );
      let verification = if accepted { "translated" } else { "mismatch" };
      assert_eq!(fs::applied_settings()[0].verification(), verification);
      fixture.clear_io(&path);
    }
  }

  #[test]
  fn epp_default_reads_as_a_static_value() {
    for (driver, observed, accepted) in [
      ("intel_pstate", "balance_performance", true),
      ("intel_cpufreq", "64", true),
      ("amd-pstate-epp", "balance_power", true),
      ("intel_pstate", "256", false),
      ("acpi-cpufreq", "balance_power", false),
    ] {
      let fixture = SystemFixture::new();
      let path = setup_single_cpu_epp(&fixture, driver);
      fixture.write(&path, "power");
      fixture.write(
        path.with_file_name("energy_performance_available_preferences"),
        "default performance balance_performance balance_power power",
      );
      let mut cpu = Cpu::all().unwrap().remove(0);
      let _managed = fs::manage_settings();
      fs::begin_settings_iteration();
      fixture.write_result(&path, Ok(observed));

      assert_eq!(
        cpu.set_epp("default").is_ok(),
        accepted,
        "{driver}: {observed}"
      );
      let applied = fs::applied_settings().remove(0);
      let verification = if accepted { "translated" } else { "mismatch" };
      assert_eq!(applied.verification(), verification);
      if accepted {
        assert_eq!(cpu.epp.as_deref(), Some(observed));
      }

      fixture.clear_io(&path);
      fs::begin_settings_iteration();
      assert!(fs::restore_unmanaged_settings().is_empty());
      assert_eq!(fs::read(path).unwrap().as_deref(), Some("power"));
    }
  }

  #[test]
  fn dynamic_epp_tracks_mode() {
    let fixture = SystemFixture::new();
    let path = setup_single_cpu_epp(&fixture, "amd-pstate-epp");
    fixture.write(
      path.with_file_name("energy_performance_available_preferences"),
      "performance balance_performance balance_power power dynamic",
    );
    let mut cpu = Cpu::all().unwrap().remove(0);
    let _managed = fs::manage_settings();
    fs::begin_settings_iteration();
    fixture.write_result(&path, Ok("dynamic(profile:balance_performance)"));

    cpu.set_epp("dynamic").unwrap();
    let applied = fs::applied_settings().remove(0);
    assert_eq!(applied.verification(), "translated");
    assert_eq!(
      cpu.epp.as_deref(),
      Some("dynamic(profile:balance_performance)")
    );

    fixture.clear_io(&path);
    fixture.write(&path, "dynamic(profile:power)");
    fs::begin_settings_iteration();
    assert!(fs::restore_unmanaged_settings().is_empty());
    assert_eq!(
      fs::read(path).unwrap().as_deref(),
      Some("balance_performance")
    );
  }

  #[test]
  fn dynamic_epp_restore_checks_ownership() {
    for externally_changed in [false, true] {
      let fixture = SystemFixture::new();
      let path = setup_single_cpu_epp(&fixture, "amd-pstate-epp");
      fixture.write(&path, "dynamic(profile:performance)");
      let mut cpu = Cpu::all().unwrap().remove(0);
      let _managed = fs::manage_settings();
      fs::begin_settings_iteration();
      cpu.set_epp("power").unwrap();

      let expected = if externally_changed {
        fixture.write(&path, "performance");
        "performance"
      } else {
        "dynamic"
      };
      fs::begin_settings_iteration();
      assert!(fs::restore_unmanaged_settings().is_empty());
      assert_eq!(fs::read(path).unwrap().as_deref(), Some(expected));
    }
  }

  #[test]
  fn numeric_epp_accepts_named_driver_readback_for_restoration() {
    let fixture = SystemFixture::new();
    let path = setup_single_cpu_epp(&fixture, "intel_pstate");
    fixture.write(&path, "balance_power");
    let mut cpu = Cpu::all().unwrap().remove(0);
    let _managed = fs::manage_settings();
    fs::begin_settings_iteration();
    fixture.write_result(&path, Ok("performance"));

    cpu.set_epp("0").unwrap();

    let settings = fs::applied_settings();
    assert_eq!(settings.len(), 1);
    assert_eq!(settings[0].requested, "0");
    assert_eq!(settings[0].observed.as_deref(), Some("performance"));
    assert_eq!(settings[0].verification(), "translated");
    assert!(!settings[0].is_verified());
    assert_eq!(cpu.epp.as_deref(), Some("performance"));

    fixture.clear_io(&path);
    fs::begin_settings_iteration();
    assert!(fs::restore_unmanaged_settings().is_empty());
    assert_eq!(stdfs::read_to_string(path).unwrap(), "balance_power");
  }

  #[test]
  fn numeric_epp_rejects_driver_mismatches_and_restores_observed_ownership() {
    for (driver, observed) in [
      ("intel_pstate", "122"),
      ("intel_pstate", "unknown"),
      ("amd-pstate-epp", "performance"),
      ("amd-pstate-epp", "122"),
    ] {
      let fixture = SystemFixture::new();
      let path = setup_single_cpu_epp(&fixture, driver);
      let mut cpu = Cpu::all().unwrap().remove(0);
      let original = cpu.epp.clone();
      let _managed = fs::manage_settings();
      fs::begin_settings_iteration();
      fixture.write_result(&path, Ok(observed));

      let error = cpu.set_epp("123").unwrap_err();
      assert!(format!("{error}").contains("did not retain '123'"));
      assert_eq!(cpu.epp, original);
      let applied = fs::applied_settings().remove(0);
      assert_eq!(applied.observed.as_deref(), Some(observed));
      assert_eq!(applied.verification(), "mismatch");

      fixture.clear_io(&path);
      fs::begin_settings_iteration();
      assert!(fs::restore_unmanaged_settings().is_empty());
      assert_eq!(fs::read(&path).unwrap(), original);
    }
  }

  #[test]
  fn numeric_epp_does_not_swallow_a_write_error_with_named_readback() {
    let fixture = SystemFixture::new();
    let path = setup_single_cpu_epp(&fixture, "intel_pstate");
    let mut cpu = Cpu::all().unwrap().remove(0);
    let original = cpu.epp.clone();
    let _managed = fs::manage_settings();
    fs::begin_settings_iteration();
    fixture.write_result(&path, Err(ErrorKind::PermissionDenied));

    assert!(is_permission_denied(&cpu.set_epp("123").unwrap_err()));
    assert_eq!(cpu.epp, original);
    assert_eq!(fs::applied_settings(), []);
    assert_eq!(fs::read(&path).unwrap(), original);
    assert_eq!(fixture.write_count(&path), 1);
  }

  #[test]
  fn numeric_epp_read_errors_do_not_write_or_accept_translation() {
    let fixture = SystemFixture::new();
    let path = setup_single_cpu_epp(&fixture, "intel_pstate");
    let mut cpu = Cpu::all().unwrap().remove(0);
    let original = cpu.epp.clone();
    let _managed = fs::manage_settings();
    fs::begin_settings_iteration();
    fixture.fail_read(&path, ErrorKind::PermissionDenied);

    assert!(is_permission_denied(&cpu.set_epp("123").unwrap_err()));
    assert_eq!(cpu.epp, original);
    assert_eq!(fs::applied_settings(), []);
    assert_eq!(fixture.write_count(&path), 0);
  }

  #[test]
  fn numeric_epp_does_not_retry_a_transient_readback_failure_as_translation() {
    let fixture = SystemFixture::new();
    let path = setup_single_cpu_epp(&fixture, "intel_pstate");
    let mut cpu = Cpu::all().unwrap().remove(0);
    let original = cpu.epp.clone();
    let _managed = fs::manage_settings();
    fs::begin_settings_iteration();
    fixture.write_result(&path, Ok("performance"));
    fixture.fail_read_after_write(&path, ErrorKind::PermissionDenied);

    assert!(is_permission_denied(&cpu.set_epp("123").unwrap_err()));
    assert_eq!(cpu.epp, original);
    let applied = fs::applied_settings().remove(0);
    assert_eq!(applied.requested, "123");
    assert!(applied.observed.is_none());
    assert_eq!(applied.verification(), "unverified");
    assert_eq!(fixture.write_count(&path), 1);
    assert_eq!(fs::read(&path).unwrap().as_deref(), Some("performance"));

    fixture.clear_io(&path);
    fs::begin_settings_iteration();
    assert!(fs::restore_unmanaged_settings().is_empty());
    assert_eq!(fs::read(&path).unwrap().as_deref(), Some("performance"));
  }

  #[test]
  fn translated_epp_does_not_restore_over_an_external_change() {
    let fixture = SystemFixture::new();
    let path = setup_single_cpu_epp(&fixture, "intel_pstate");
    let mut cpu = Cpu::all().unwrap().remove(0);
    let _managed = fs::manage_settings();
    fs::begin_settings_iteration();
    fixture.write_result(&path, Ok("performance"));
    cpu.set_epp("0").unwrap();

    fixture.clear_io(&path);
    fixture.write(&path, "power");
    fs::begin_settings_iteration();
    assert!(fs::restore_unmanaged_settings().is_empty());
    assert_eq!(fs::applied_settings(), []);
    assert_eq!(fs::read(&path).unwrap().as_deref(), Some("power"));
  }

  #[test]
  fn failed_dma_request_keeps_the_previous_request_until_release() {
    let fixture = SystemFixture::new();
    let device = "/dev/cpu_dma_latency";
    fixture.write(device, []);

    let mut request = DmaLatency::default();
    request.apply(Some(100)).unwrap();
    assert_eq!(
      stdfs::read(fixture.path(device)).unwrap(),
      100i32.to_ne_bytes()
    );

    // A new request cannot open the device, but the existing handle survives.
    stdfs::remove_file(fixture.path(device)).unwrap();
    assert!(request.apply(Some(200)).is_err());
    assert_eq!(request.current, Some(100));
    assert!(request.file.is_some());

    request.apply(None).unwrap();
    assert!(request.file.is_none());
    assert_eq!(request.current, None);
  }

  #[test]
  fn one_failed_cpu_setting_does_not_skip_the_others() {
    let fixture = SystemFixture::new();
    let policy = fixture.policy(0, &[0], "intel_pstate");
    fixture.cpu_telemetry(&[0]);
    let epb_path = "/sys/devices/system/cpu/cpu0/power/energy_perf_bias";
    fixture.write(epb_path, "6");
    let governor_path = policy.join("scaling_governor");
    let epp_path = policy.join("energy_performance_preference");
    fixture.write_result(&governor_path, Err(ErrorKind::PermissionDenied));

    let mut cpu = Cpu::all().unwrap().remove(0);
    let error = Delta {
      governor: Some("performance".to_owned().into()),
      energy_performance_preference: Some("missing".to_owned().into()),
      energy_perf_bias: Some("0".to_owned().into()),
      frequency_minimum: Some(Frequency::from_khz(1_000_000).unwrap().into()),
      ..Delta::default()
    }
    .apply(&mut cpu)
    .unwrap_err();

    let message = format!("{error}");
    assert!(message.contains("changing governors"));
    assert!(message.contains("EPP value 'missing' is not available"));
    assert_eq!(fixture.write_count(&governor_path), 1);
    assert_eq!(fixture.write_count(&epp_path), 0);
    assert_eq!(stdfs::read_to_string(fixture.path(epb_path)).unwrap(), "0");
    assert_eq!(
      stdfs::read_to_string(policy.join("scaling_min_freq")).unwrap(),
      "1000000"
    );
  }

  #[test]
  fn one_failed_global_cpu_setting_does_not_skip_the_others() {
    let fixture = SystemFixture::new();
    let minimum = "/sys/devices/system/cpu/intel_pstate/min_perf_pct";
    let maximum = "/sys/devices/system/cpu/intel_pstate/max_perf_pct";
    let no_turbo = "/sys/devices/system/cpu/intel_pstate/no_turbo";
    fixture.write(minimum, "10");
    fixture.write(maximum, "100");
    fixture.write(no_turbo, "0");
    fixture.write("/dev/cpu_dma_latency", []);
    fixture.write_result(minimum, Err(ErrorKind::PermissionDenied));

    let mut dma_latency = DmaLatency::default();
    let error = GlobalDelta {
      turbo:                          Some(false.into()),
      pstate_min_performance_percent: Some(20u8.into()),
      pstate_max_performance_percent: Some(80u8.into()),
      dma_latency_us:                 Some(100),
    }
    .apply(iter::empty(), &mut dma_latency)
    .unwrap_err();

    assert!(format!("{error}").contains("minimum performance"));
    assert_eq!(stdfs::read_to_string(fixture.path(minimum)).unwrap(), "10");
    assert_eq!(stdfs::read_to_string(fixture.path(maximum)).unwrap(), "80");
    assert_eq!(stdfs::read_to_string(fixture.path(no_turbo)).unwrap(), "1");
    assert_eq!(dma_latency.current, Some(100));
  }

  #[test]
  fn rejected_cpu_io_preserves_state_and_recovers() {
    let fixture = SystemFixture::new();
    let policy = fixture.policy(0, &[0], "acpi-cpufreq");
    fixture.cpu_telemetry(&[0]);
    let mut cpu = Cpu::all().unwrap().pop().unwrap();
    let governor = policy.join("scaling_governor");

    fixture.write_result(&governor, Err(ErrorKind::PermissionDenied));
    assert!(cpu.set_governor("performance").is_err());
    assert_eq!(cpu.governor.as_deref(), Some("powersave"));
    assert_eq!(stdfs::read_to_string(&governor).unwrap(), "powersave");

    fixture.clear_io(&governor);
    cpu.set_governor("performance").unwrap();

    fixture.fail_read(&governor, ErrorKind::PermissionDenied);
    assert!(Cpu::all().is_err());

    fixture.clear_io(&governor);
    let scanned = Cpu::all().unwrap().pop().unwrap();
    assert_eq!(scanned.governor.as_deref(), Some("performance"));
  }

  #[test]
  fn current_frequency_prefers_cpuinfo_and_falls_back_to_scaling() {
    let fixture = SystemFixture::new();
    let policy = fixture.policy(0, &[0], "acpi-cpufreq");
    fixture.cpu_telemetry(&[0]);
    let cpuinfo_frequency = policy.join("cpuinfo_cur_freq");

    fixture.write(&cpuinfo_frequency, "1234567");
    let cpu = Cpu::all().unwrap().pop().unwrap();
    assert_eq!(cpu.frequency.unwrap().as_khz(), 1_234_567);

    stdfs::remove_file(cpuinfo_frequency).unwrap();
    let cpu = Cpu::all().unwrap().pop().unwrap();
    assert_eq!(cpu.frequency.unwrap().as_khz(), 1_500_000);
  }

  #[test]
  fn clamped_first_bound_prevents_an_invalid_second_write() {
    let fixture = SystemFixture::new();
    let policy = fixture.policy(0, &[0], "acpi-cpufreq");
    fixture.cpu_telemetry(&[0]);
    let minimum = policy.join("scaling_min_freq");
    let maximum = policy.join("scaling_max_freq");
    fixture.write(&maximum, "1000000");
    fixture.write_result(&maximum, Ok("1500000"));

    let mut cpu = Cpu::all().unwrap().pop().unwrap();
    let result = Delta {
      frequency_minimum: Some(Frequency::from_khz(2_000_000).unwrap().into()),
      frequency_maximum: Some(Frequency::from_khz(3_000_000).unwrap().into()),
      ..Delta::default()
    }
    .apply(&mut cpu);

    assert!(result.is_err());
    assert_eq!(fixture.write_count(&minimum), 0);
    assert_eq!(stdfs::read_to_string(&minimum).unwrap(), "800000");
    assert_eq!(stdfs::read_to_string(&maximum).unwrap(), "1500000");
  }

  #[test]
  fn frequency_transitions_preserve_valid_intermediate_bounds_and_origins() {
    let minimum_rule = Arc::new(fs::RuleOrigin {
      name:     "minimum".into(),
      priority: 10,
    });
    let maximum_rule = Arc::new(fs::RuleOrigin {
      name:     "maximum".into(),
      priority: 20,
    });
    for ((old_min, old_max), (new_min, new_max)) in [
      ((800_000, 1_000_000), (2_000_000, 3_000_000)),
      ((2_000_000, 3_000_000), (800_000, 1_000_000)),
      ((1_000_000, 2_000_000), (800_000, 3_000_000)),
      ((800_000, 3_000_000), (1_000_000, 2_000_000)),
      ((800_000, 3_000_000), (2_000_000, 2_000_000)),
    ] {
      let fixture = SystemFixture::new();
      let policy = fixture.policy(0, &[0], "acpi-cpufreq");
      fixture.cpu_telemetry(&[0]);
      let minimum = policy.join("scaling_min_freq");
      let maximum = policy.join("scaling_max_freq");
      fixture.write(&minimum, old_min.to_string());
      fixture.write(&maximum, old_max.to_string());
      fixture.enforce_bounds(&minimum, &maximum);
      let _settings = fs::manage_settings();
      fs::begin_settings_iteration();

      let mut cpu = Cpu::all().unwrap().pop().unwrap();
      let mut set_minimum = Delta {
        frequency_minimum: Some(Frequency::from_khz(new_min).unwrap().into()),
        ..Delta::default()
      };
      set_minimum
        .frequency_minimum
        .as_mut()
        .unwrap()
        .set_rule(&minimum_rule);
      let mut set_maximum = Delta {
        frequency_maximum: Some(Frequency::from_khz(new_max).unwrap().into()),
        ..Delta::default()
      };
      set_maximum
        .frequency_maximum
        .as_mut()
        .unwrap()
        .set_rule(&maximum_rule);
      set_minimum.or(&set_maximum).apply(&mut cpu).unwrap();

      assert_eq!(
        stdfs::read_to_string(&minimum).unwrap(),
        new_min.to_string()
      );
      assert_eq!(
        stdfs::read_to_string(&maximum).unwrap(),
        new_max.to_string()
      );
      let settings = fs::applied_settings();
      for (path, rule) in [(&minimum, &minimum_rule), (&maximum, &maximum_rule)]
      {
        let origin = settings
          .iter()
          .find(|setting| &setting.path == path)
          .and_then(|setting| setting.rule.as_ref());
        assert_eq!(origin, Some(rule.as_ref()), "{}", path.display());
      }
    }
  }

  #[test]
  fn invalid_frequency_targets_leave_both_bounds_untouched() {
    for (minimum, maximum) in [
      (Some(2_000_000), Some(1_000_000)),
      (Some(2_500_000), None),
      (None, Some(800_000)),
      (Some(700_000), Some(2_000_000)),
      (Some(1_000_000), Some(3_100_000)),
    ] {
      let fixture = SystemFixture::new();
      let policy = fixture.policy(0, &[0], "acpi-cpufreq");
      fixture.cpu_telemetry(&[0]);
      let min_path = policy.join("scaling_min_freq");
      let max_path = policy.join("scaling_max_freq");
      fixture.write(&min_path, "1000000");
      fixture.write(&max_path, "2000000");

      let mut cpu = Cpu::all().unwrap().pop().unwrap();
      let result = Delta {
        frequency_minimum: minimum
          .map(|value| Frequency::from_khz(value).unwrap().into()),
        frequency_maximum: maximum
          .map(|value| Frequency::from_khz(value).unwrap().into()),
        ..Delta::default()
      }
      .apply(&mut cpu);

      assert!(result.is_err(), "accepted {minimum:?}, {maximum:?}");
      assert_eq!(fixture.write_count(&min_path), 0);
      assert_eq!(fixture.write_count(&max_path), 0);
      assert_eq!(stdfs::read_to_string(&min_path).unwrap(), "1000000");
      assert_eq!(stdfs::read_to_string(&max_path).unwrap(), "2000000");
    }
  }

  #[test]
  fn clamped_frequency_records_readback_and_restores_original() {
    let fixture = SystemFixture::new();
    let policy = fixture.policy(0, &[0], "acpi-cpufreq");
    fixture.cpu_telemetry(&[0]);
    let _settings = fs::manage_settings();
    fs::begin_settings_iteration();
    let minimum = policy.join("scaling_min_freq");
    fixture.write_result(&minimum, Ok("900000"));
    let mut cpu = Cpu::all().unwrap().pop().unwrap();
    Delta {
      frequency_minimum: Some(Frequency::from_khz(1_000_000).unwrap().into()),
      ..Delta::default()
    }
    .apply(&mut cpu)
    .unwrap();

    let settings = fs::applied_settings();
    assert_eq!(settings.len(), 1);
    assert_eq!(settings[0].requested, "1000000");
    assert_eq!(settings[0].observed.as_deref(), Some("900000"));
    assert_eq!(settings[0].verification(), "clamped");
    assert_eq!(stdfs::read_to_string(&minimum).unwrap(), "900000");

    fixture.clear_io(&minimum);
    fs::begin_settings_iteration();
    assert!(fs::restore_unmanaged_settings().is_empty());
    assert_eq!(stdfs::read_to_string(&minimum).unwrap(), "800000");
  }

  #[test]
  fn shared_policy_writes_keep_one_original_value() {
    let fixture = SystemFixture::new();
    let governor_path = fixture
      .policy(0, &[0, 1], "intel_pstate")
      .join("scaling_governor");
    fixture.cpu_telemetry(&[0, 1]);

    let _settings = fs::manage_settings();
    fs::begin_settings_iteration();
    let mut cpus = Cpu::all().unwrap();
    cpus.sort_by_key(|cpu| cpu.number);
    assert_eq!(cpus.len(), 2);
    let policy = cpus[0].policy.as_ref().unwrap();
    assert_eq!(policy.related_cpus, [0, 1]);
    assert_eq!(policy.driver.as_deref(), Some("intel_pstate"));

    cpus[0].set_governor("performance").unwrap();
    cpus[1].set_governor("powersave").unwrap();

    let settings = fs::applied_settings();
    assert_eq!(settings.len(), 1);
    assert_eq!(settings[0].path, governor_path);

    fs::begin_settings_iteration();
    assert!(fs::restore_unmanaged_settings().is_empty());
    assert_eq!(stdfs::read_to_string(governor_path).unwrap(), "powersave");
  }

  #[test]
  fn legacy_cpufreq_directories_remain_writable() {
    let fixture = SystemFixture::new();
    let policy = fixture.policy(0, &[0], "acpi-cpufreq");
    fixture.cpu_telemetry(&[0]);
    let legacy = fixture.path("/sys/devices/system/cpu/cpu0/cpufreq");
    stdfs::remove_file(&legacy).unwrap();
    stdfs::rename(&policy, &legacy).unwrap();

    let mut cpu = Cpu::all().unwrap().pop().unwrap();
    assert_eq!(cpu.policy.as_ref().unwrap().name, "cpu0");
    cpu.set_governor("performance").unwrap();
    assert_eq!(
      stdfs::read_to_string(legacy.join("scaling_governor")).unwrap(),
      "performance"
    );
  }

  #[test]
  fn policy_discovery_falls_back_to_affected_cpus_and_rejects_invalid_lists() {
    let fixture = SystemFixture::new();
    let policy = fixture.policy(0, &[0, 1], "acpi-cpufreq");
    fixture.cpu_telemetry(&[0, 1]);
    let affected_cpus = policy.join("affected_cpus");

    stdfs::remove_file(policy.join("related_cpus")).unwrap();
    let cpu = Cpu::all().unwrap().pop().unwrap();
    assert_eq!(cpu.policy.as_ref().unwrap().related_cpus, [0, 1]);

    fixture.write(&affected_cpus, "invalid");
    assert!(Cpu::all().is_err());

    fixture.write(&affected_cpus, "1 0 1");
    let cpu = Cpu::all().unwrap().pop().unwrap();
    assert_eq!(cpu.policy.as_ref().unwrap().related_cpus, [0, 1]);
  }
}
