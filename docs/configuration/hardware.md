# Hardware support and changes

## Support Matrix

Watt selects CPU controls by sysfs file presence rather than cpufreq driver
name. Numeric EPP is the only exception and requires `intel_pstate` or
`amd-pstate-epp`. The table lists controls exercised by the emulated-sysfs test
suite, not kernel or firmware behavior.

<!--markdownlint-disable MD013-->

| Control | Sysfs interface | Covered drivers or devices |
| --- | --- | --- |
| Governor | `cpufreq/policyN/scaling_governor` | `intel_pstate`, `amd-pstate-epp`, `acpi-cpufreq` |
| Frequency bounds | `scaling_min_freq`, `scaling_max_freq` | `intel_pstate`, `amd-pstate-epp`, `acpi-cpufreq` |
| Legacy per-CPU cpufreq | `cpuN/cpufreq` directory (not a policy symlink) | `acpi-cpufreq` |
| EPP | `energy_performance_preference` (named and numeric) | `intel_pstate` (with named readback), `amd-pstate-epp` |
| EPB | `cpuN/power/energy_perf_bias` | Any CPU, with or without cpufreq |
| Global boost | `intel_pstate/no_turbo` (inverted), `amd_pstate/cpufreq/boost`, `cpufreq/amd_pstate_enable_boost`, `cpufreq/boost` | First file present, in order |
| Per-policy boost | `cpufreq/policyN/boost` (or per-CPU cpufreq `boost` fallback) | `amd-pstate-epp` |
| P-State limits | `intel_pstate/min_perf_pct`, `intel_pstate/max_perf_pct` | `intel_pstate` |
| Uncore frequency | `intel_uncore_frequency/*/min_freq_khz`, `max_freq_khz` | Intel uncore devices |
| Platform profile | `/sys/firmware/acpi/platform_profile` | ACPI platform profile |
| Charge thresholds | `charge_control_start_threshold`, `charge_control_end_threshold` | Standard `power_supply` API |

<!--markdownlint-enable MD013-->

Detection of boost disabled outside Watt is tested on `intel_pstate/no_turbo`
and `amd-pstate-epp` per-policy boost.

## Hardware Changes

Each polling cycle rescans CPUs, power supplies, disks, USB devices, GPUs and
uncore devices. New devices are managed starting on the next cycle, and Watt
emits `CapabilitiesChanged` when reported capabilities change.

Watt tracks saved originals by resolved sysfs path rather than device name, so a
device reappearing under a new alias (`card1` instead of `card0`) retains its
restoration state. A cpufreq policy remains owned while its directory and at
least one member CPU exist; a multi-alias device remains owned while any alias
exists.

When a device's sysfs directory disappears, Watt discards its saved originals
without reporting a restoration error and skips it on shutdown. If the device
returns later, it is treated as new and its current values become the originals.
When a scan fails for an existing device (such as on a permission error), Watt
reports the scan error, keeps the saved originals, and neither applies nor
restores settings for it until a scan succeeds or the device disappears.
