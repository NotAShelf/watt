# Actions and targets

Sections with a `*.for` selector (`cpu`, `power`, `uncore`, `disk`, `usb`,
`gpu`) apply to every detected target when `for` is omitted. `vm`, `audio`,
`disk.alpm`, `power.platform-profile`, `cpu.turbo`, `cpu.pstate-*` and
`cpu.dma-latency-us` apply globally.

## CPU Actions

- `cpu.for`: list of CPU IDs, such as `[0, 1]`
- `cpu.governor`: governor string
- `cpu.energy-performance-preference`: EPP name or integer from `0` to `255`
- `cpu.energy-perf-bias`: EPB string
- `cpu.frequency-mhz-minimum`: positive minimum scaling frequency in MHz,
  rounded to the nearest kHz
- `cpu.frequency-mhz-maximum`: positive maximum scaling frequency in MHz,
  rounded to the nearest kHz
- `cpu.turbo`: global turbo/boost boolean
- `cpu.pstate-min-performance-percent`: Intel P-State minimum percentage
- `cpu.pstate-max-performance-percent`: Intel P-State maximum percentage
- `cpu.dma-latency-us`: global `/dev/cpu_dma_latency` request in microseconds,
  up to `2147483647`
- `cpu.pm-qos-resume-latency-us`: per-CPU PM QoS resume latency in microseconds
  or `"n/a"`

Governor, EPP and frequency bounds apply to the entire cpufreq policy containing
each selected CPU; EPB and resume latency apply only to the selected CPUs. Rule
priority resolves across all CPUs sharing a policy. If CPU-dependent expressions
within one rule disagree on a policy-wide setting, the lowest-numbered CPU wins.
`GetCpuPolicies` lists policy membership, including offline CPUs.

In a rule's `if` condition, availability predicates and fallbacks only accept
values advertised by every discovered CPU. Inside `cpu` actions they evaluate
per CPU, so different policies can select different fallbacks.

Current frequency is read from `cpuinfo_cur_freq`, falling back to
`scaling_cur_freq`; both are driver-reported estimates.

Numeric EPP (`0` to `255`) requires `intel_pstate` or `amd-pstate-epp`, and the
driver may still reject it. Prefer advertised names and fallbacks for portable
rules. Intel P-State reads back a name when the written integer matches it (`0`
for `performance`, `192` for `balance_power`, `255` for `power` and its
model-specific value for `balance_performance`). Watt reports a matching name as
`translated` and any other name as `mismatch`.

`GetBoostCapabilities` returns the selected boost sysfs paths, `global` or
`policy` scope, and whether `1` disables boost. An empty result means no
supported control was found. A control can exist without write permission; read
and write failures are reported in daemon errors.

## Power Supply Actions

- `power.for`: list of power supply names, such as `["BAT0"]`
- `power.charge-threshold-start`: charge start threshold percentage
- `power.charge-threshold-end`: charge stop threshold percentage
- `power.platform-profile`: global ACPI platform profile string

Charge threshold support depends on hardware. Watt supports threshold paths used
by Lenovo, ASUS, Huawei, Framework and the standard `power_supply` API.

## Intel Uncore Actions

Targets devices under `/sys/devices/system/cpu/intel_uncore_frequency`:

- `uncore.for`: list of uncore device names
- `uncore.frequency-khz-minimum`: minimum uncore frequency in kHz
- `uncore.frequency-khz-maximum`: maximum uncore frequency in kHz

## VM Memory Actions

Controls Linux virtual memory sysctls, not virtual machines. Dirty byte and
dirty ratio pairs are mutually exclusive, matching kernel sysctl behavior:

- `vm.dirty-bytes`: dirty page limit in bytes
- `vm.dirty-ratio`: dirty page limit as a percentage of memory
- `vm.dirty-background-bytes`: background writeback threshold in bytes
- `vm.dirty-background-ratio`: background writeback threshold as a percentage
- `vm.transparent-hugepages`: `"always"`, `"madvise"` or `"never"`
- `vm.transparent-hugepage-defrag`: `"always"`, `"defer"`, `"defer+madvise"`,
  `"madvise"` or `"never"`

## Disk Actions

When `disk.for` is omitted, per-disk settings apply to all detected non-loop,
non-removable block devices.

- `disk.for`: list of block device names, such as `["sda", "nvme0n1"]`
- `disk.scheduler`: block I/O scheduler string
- `disk.readahead-kib`: read-ahead size in KiB
- `disk.apm`: value passed to `hdparm -B`
- `disk.spindown`: value passed to `hdparm -S`
- `disk.alpm`: global SATA ALPM policy for SCSI hosts (skips external or
  hotplug-capable AHCI ports to preserve hotplug removal detection, and writes
  each eligible control once even when multiple SCSI host aliases refer to it)

`disk.apm` and `disk.spindown` require `hdparm` and compatible drives. Watt only
invokes `hdparm` when one of those fields is configured.

## USB Actions

When `usb.for` is omitted, settings apply to all detected USB devices with power
control files.

- `usb.for`: list of USB sysfs device names, such as `["1-1"]`
- `usb.autosuspend`: boolean (`true` writes `auto`, `false` writes `on`)
- `usb.autosuspend-delay-seconds`: autosuspend delay in seconds

## Audio Actions

Targets `snd_hda_intel` and `snd_ac97_codec` module parameters when those sysfs
files exist:

- `audio.timeout-seconds`: codec power-save timeout
- `audio.reset-controller`: boolean controller reset policy

## GPU Actions

When `gpu.for` is omitted, settings apply to detected DRM cards with supported
AMD power files.

- `gpu.for`: list of DRM card names, such as `["card0"]`
- `gpu.panel-power-savings`: AMDGPU panel power savings level from `0` to `4`
- `gpu.radeon-powersave`: `default`, `auto`, `low`, `mid`, `high`, `dynpm`,
  `dpm-battery`, `dpm-balanced` or `dpm-performance`

## Example

<!--markdownlint-disable MD013-->

```toml
[[rule]]
name = "battery-policy"
if.all = ["?discharging", { is-less-than = 0.5, value = "%power-supply-charge" }]
priority = 80

cpu.governor = { first-available-governor = ["powersave", "schedutil"] }
cpu.energy-performance-preference = { first-available-energy-performance-preference = ["power", "balance_power"] }
cpu.frequency-mhz-maximum = { if = "?frequency-available", then = 1800 }
cpu.turbo = { if = "?turbo-available", then = false }
cpu.pstate-max-performance-percent = 60
cpu.pm-qos-resume-latency-us = "n/a"

power.platform-profile = { first-available-platform-profile = ["low-power", "quiet"] }
power.charge-threshold-start = 40
power.charge-threshold-end = 80

vm.dirty-ratio = 30
vm.dirty-background-ratio = 10
vm.transparent-hugepages = "madvise"

disk.readahead-kib = 4096
disk.alpm = "med_power_with_dipm"
usb.autosuspend = true
usb.autosuspend-delay-seconds = 2
audio.timeout-seconds = 10
audio.reset-controller = true
gpu.panel-power-savings = { if.is-chassis-type = "laptop", then = 3 }
```

<!--markdownlint-enable MD013-->

## Compatibility Notes

Most settings write to Linux sysfs, procfs or device files and require root
privileges. Unsupported hardware appears as a missing sysfs file, an unavailable
predicate or a runtime write error from the kernel. See the
[support matrix](hardware.md#support-matrix) for covered controls, run
`watt --verify-config=hardware` to check which controls exist on a machine, and
check `watt config errors` for writes rejected at runtime.
