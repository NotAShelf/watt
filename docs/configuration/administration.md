# Loading, verification and daemon administration

## Installing Without NixOS

The NixOS module installs everything below. On other distributions, install the
`watt` binary and the two files under `dbus/`:

```sh
install -Dm644 dbus/net.hadess.PowerProfiles.conf \
  /etc/dbus-1/system.d/net.hadess.PowerProfiles.conf
install -Dm644 dbus/dev.notashelf.watt.policy \
  /usr/share/polkit-1/actions/dev.notashelf.watt.policy
systemctl reload dbus
```

`net.hadess.PowerProfiles.conf` permits root to own `dev.notashelf.Watt`,
`net.hadess.PowerProfiles` and `org.freedesktop.UPower.PowerProfiles` and
permits any user to call them.
`dev.notashelf.watt.policy` defines the polkit actions in
[Daemon Commands](#daemon-commands); without it, authorized requests are denied.

Watt ships no D-Bus activation file, so start it manually or under a service
manager as root:

```ini
[Unit]
Description=Watt power management daemon
Conflicts=power-profiles-daemon.service tlp.service auto-cpufreq.service

[Service]
ExecStart=/usr/bin/watt
ExecReload=/bin/kill -HUP $MAINPID
Restart=on-failure
StateDirectory=watt
Environment=WATT_CONFIG=/etc/watt.toml
Environment=WATT_STATE_PATH=%S/watt/profile.toml

[Install]
WantedBy=multi-user.target
```

Omit `WATT_CONFIG` to use the built-in defaults. Stop `power-profiles-daemon`
first so it does not hold `net.hadess.PowerProfiles` or
`org.freedesktop.UPower.PowerProfiles` and block Watt from registering on
D-Bus. Without D-Bus, Watt still tunes, reloads on SIGHUP and restores
settings, but daemon CLI commands cannot reach it.

## Configuration Sources

Configuration is loaded in this order:

1. `--config /path/to/config.toml`
2. `WATT_CONFIG=/path/to/config.toml`
3. Built-in default (`crates/config/src/config.toml`)

Send SIGHUP (or run `watt config reload`) to reload a file-backed configuration.
Invalid configurations are rejected and the previous configuration stays active.
On built-in defaults, reload is a no-op. Changing `[metrics]` requires a restart
and is rejected on reload.

Thermal degradation reporting is disabled by default. Set
`thermal.degradation-threshold-celsius` to report `high-operating-temperature`
when a CPU reaches that temperature.

When built with `--features metrics`, a top-level `[metrics]` table configures
the Prometheus endpoint:

```toml
[metrics]
listen-addr = "::"
port = 9790
```

The endpoint exports the following metrics:

- Gauges: `watt_healthy`, `watt_runtime_error_count`, `watt_poll_*`,
  `watt_evaluation_elapsed_seconds`, `watt_cpu_sample_count`,
  `watt_duration_metrics_available`, `watt_duration_metrics_omitted`
- Counter: `watt_evaluations_total`

Rule names, paths and error messages are never used as labels.

## Verifying Configuration

Run `watt --config /path/to/config.toml --verify-config` to validate a file
without starting the daemon or touching hardware (omit `--config` to check
`WATT_CONFIG` or the built-in default). Use `--verify-config=hardware` to check
it against discovered CPUs, power supplies and peripherals without writing
anything or running `hdparm`. Run `watt config verify /path/to/config.toml`
(with optional `--hardware`) to verify through a running daemon instead. Errors
exit nonzero; warnings alone exit 0. No configuration is applied.

Static checks run on every rule, including rules whose `if` condition is false,
and reject:

- TOML syntax errors, unknown fields and duplicate rule names or priorities
- type errors (such as a string for `cpu.turbo` or a non-list `for` selector)
- out-of-range literals (CPU and uncore bounds, P-State percentages, charge
  thresholds, VM dirty limits, disk, USB, audio, GPU and latency values, and
  hugepage modes)
- minimums above maximums, or setting both VM dirty bytes and dirty ratio
- constant arithmetic that overflows or produces NaN or infinity

Constant expressions are folded before validation; expressions depending on
telemetry or hardware are checked at runtime.

Warnings report always-true or always-false conditions, rules fully shadowed by
higher-priority rules, empty `first-available-*` lists, and `cpu-usage-since` or
`load-average-since` windows that are zero or longer than retained history. With
`--hardware`, Watt also warns on missing controls, unsupported values, fallbacks
with no advertised match, and CPU settings that also change unselected CPUs in
the same cpufreq policy. Incomplete hardware discovery is an error. Driver write
acceptance and permissions are only known at runtime.

## Daemon Commands

These commands query or control the running daemon over the system D-Bus:

- `watt config show`: prints the loaded configuration as normalized TOML
  (comments and formatting are not preserved). Pass `--default` to print the
  built-in default offline.
- `watt config active`: prints rules matched on the latest poll in priority
  order. `--watch` streams snapshots separated by `--`; rapid changes may
  coalesce.
- `watt config status`: prints profile, telemetry, error count and polling
  interval.
- `watt config errors`: prints current runtime errors.
- `watt config rules`: prints loaded rules and their priorities.
- `watt config capabilities`: prints discovered CPU and device capabilities.
- `watt config settings`: prints managed settings and which rule owns each one.
- `watt config polling`: prints the adaptive polling interval and sample
  counts.
- `watt config profile get`: prints the active power profile.
- `watt config reload`: reloads the configuration file.
- `watt config profile set PROFILE`: selects a power profile.
- `watt config schema`: prints a JSON Schema for the current build
  (feature-gated fields such as `metrics` only appear when enabled).

Pass `--json` to any read-only query (`status`, `errors`, `rules`,
`capabilities`, `settings`, `polling`, `active` or `profile get`) to emit one
newline-terminated JSON record, for example `watt config --json settings`. With
`active --watch`, it prints JSON Lines. Missing optional fields mean
unavailable, and key order is not guaranteed. Mutations, `verify`, `show` and
`schema` reject `--json`.

Polkit governs `dev.notashelf.watt.reload`, `dev.notashelf.watt.set-profile` and
`dev.notashelf.watt.hold-profile`. A client can always release its own hold;
releasing another client's hold requires
`dev.notashelf.watt.release-any-profile-hold` (administrator authentication by
default). If polkit is unavailable or denies the request, it fails with an
access-denied error. Interactive prompts require the D-Bus
`AllowInteractiveAuth` flag.

## D-Bus API

Native service: `dev.notashelf.Watt` at `/dev/notashelf/Watt`.
`InterfaceVersion` is `1`. Wire types and field meanings remain compatible
within a version; new methods, signals and dictionary keys may be added, so
clients must ignore unknown keys.

<!--markdownlint-disable MD013-->

| Method                     | Result     | Contents                                                          |
| -------------------------- | ---------- | ----------------------------------------------------------------- |
| `GetStatus`                | `a{sv}`    | Profile, telemetry, errors, polling interval                      |
| `GetRules`                 | `a(sq)`    | Rule names and priorities                                         |
| `GetAppliedRules`          | `as`       | Rules matched on the latest poll                                  |
| `GetCpuPolicies`           | `a(ssaus)` | Policy name, sysfs path, related CPUs (including offline), driver |
| `GetCpuCapabilities`       | `aa{sv}`   | Per-CPU controls and optional integer `min-khz`/`max-khz` bounds  |
| `GetBoostCapabilities`     | `a{sv}`    | Boost paths, `global` or `policy` scope, inversion flag           |
| `GetDeviceCapabilities`    | `aa{sv}`   | `subsystem`, `name`, `path`, `controls`, `available-values`       |
| `GetAppliedSettings`       | `a(ssss)`  | Path, requested value, observed value, verification               |
| `GetAppliedSettingDetails` | `aa{sv}`   | Same plus `rule`, `priority` and affected `cpus` when available   |
| `GetPollingDiagnostics`    | `a{sv}`    | Polling interval calculation and sample availability              |
| `GetRecentErrors`          | `as`       | Up to 32 current errors, newest first                             |
| `GetConfig`                | `s`        | Loaded configuration as normalized TOML                           |
| `VerifyConfiguration`      | `a(ssqss)` | Severity, rule, priority, field and message for supplied TOML     |
| `Reload`                   | empty      | Reload configuration file and wait for result                     |

| Property              | Sig      | Contents                                                       |
| --------------------- | -------- | -------------------------------------------------------------- |
| `Version`             | `s`      | Watt version, such as `1.4.0`                                  |
| `InterfaceVersion`    | `u`      | Native interface version                                       |
| `RuleCount`           | `u`      | Loaded rule count                                              |
| `CpuCount`            | `u`      | CPUs found by the latest scan                                  |
| `ErrorCount`          | `u`      | Current runtime errors (at most 32)                            |
| `LatestError`         | `s`      | Most recent current error, or empty                            |
| `PerformanceDegraded` | `s`      | Degradation reason in `performance` profile, or empty          |
| `DegradedConditions`  | `aa{sv}` | Current runtime errors as `context` and `message` dictionaries |

<!--markdownlint-enable MD013-->

All properties are read-only. `ErrorCount`, `LatestError`, `PerformanceDegraded`
and `DegradedConditions` emit `PropertiesChanged`; `RuleCount` and `CpuCount` do
not, so re-read them after a reload or hardware change. Queries return polling
snapshots without rescanning hardware; a listed control may still be unwritable
or reject a value.

`GetStatus` always returns `profile`, `is-discharging`, `error-count` and
`performance-degraded`, plus `cpu-usage` (percent), `cpu-temperature` (degrees
Celsius), `polling-delay-ms` and `latest-error` when available.

Setting verification is `verified` (exact readback), `clamped` (kernel adjusted
a frequency bound, often to a firmware or hardware limit), `translated` (Intel
P-State returned a named EPP for a numeric write), `mismatch` (different
readback) or `unverified` (no readback; observed value is `""`). DMA latency
requests and `hdparm` settings are omitted. `GetAppliedSettingDetails` adds
`cpus` (`au`) for policy controls (every logical CPU in the policy, including
offline CPUs) and per-CPU controls, omitting it for global controls such as
`no_turbo`.

`GetPollingDiagnostics` returns `base-interval-seconds`,
`current-interval-seconds`, `next-interval-seconds`, `idle-factor`,
`volatility-factor`, `requested-delay-seconds`, `smoothed-delay-seconds`,
`clamped-delay-seconds`, `evaluation-elapsed-seconds`, sample counts and
availability flags. `duration-metrics` lists up to 32 `cpu-usage-since` and
`load-average-since` windows with `metric`, `rule`, `priority`, `window-seconds`
(omitted when computed at runtime), `required-samples`, `sample-count` and
`available`.

`VerifyConfiguration(contents, hardware)` accepts up to 1 MiB of TOML and runs
one request at a time. Oversized or concurrent requests, or reloads while the
reload queue is full, fail with `org.freedesktop.DBus.Error.LimitsExceeded`.

`PerformanceDegraded` is only set in the `performance` profile, checked in
order:

1. `policy-error`: a runtime operation is failing (see `DegradedConditions` or
   `watt config errors`); clears on the next successful cycle.
2. `high-operating-temperature`: a CPU reached
   `thermal.degradation-threshold-celsius` (disabled unless configured; hardware
   may be throttling).
3. `turbo-disabled`: CPU boost is disabled outside Watt (firmware, BIOS or
   another tool). Boost disabled by Watt rules is not reported.

`DegradedConditions` lists current failures in any profile; entries disappear
once the operation succeeds or is no longer requested.

Signals: `AppliedRulesChanged`, `AppliedSettingsChanged` and
`CapabilitiesChanged` notify snapshot changes; re-query to read the new state.
`ConfigurationReloaded(success, message)` reports SIGHUP and `Reload` outcomes
(apply errors can still follow a successful reload). Changes are checked once
per second, so rapid changes may coalesce and missed signals are not replayed.

### Power Profiles Interface

The power-profiles-daemon compatible interface is served under two names,
as in power-profiles-daemon 0.20 and later: `net.hadess.PowerProfiles` at
`/net/hadess/PowerProfiles`, and `org.freedesktop.UPower.PowerProfiles` at
`/org/freedesktop/UPower/PowerProfiles`. KDE Plasma 6 and `powerprofilesctl`
0.30 use only the latter.

Both names share one state. Watt signals each change on both, with the new
property values in `PropertiesChanged`, as power-profiles-daemon does. The
profiles are listed lowest power first: `power-saver`, `balanced` and
`performance`. Watt applies changes to the effective profile immediately,
without waiting for the next poll.

<!--markdownlint-disable MD013-->

| Member                 | Kind     | Sig      | Contents                                                                   |
| ---------------------- | -------- | -------- | -------------------------------------------------------------------------- |
| `ActiveProfile`        | property | `s`      | Effective profile; writing sets preferred profile and releases all holds   |
| `Profiles`             | property | `aa{sv}` | `Profile`, `Driver`, `CpuDriver` (`watt`)                                  |
| `Version`              | property | `s`      | Watt's version                                                             |
| `Actions`              | property | `as`     | Always empty                                                               |
| `PerformanceDegraded`  | property | `s`      | Same value as the native property                                          |
| `PerformanceInhibited` | property | `s`      | Reason of one active hold, or empty                                        |
| `ActiveProfileHolds`   | property | `aa{sv}` | `Profile`, `Reason`, `ApplicationId` per hold                              |
| `HoldProfile`          | method   | `sss`    | Hold `performance` or `power-saver` (reason, app ID); returns cookie (`u`) |
| `ReleaseProfile`       | method   | `u`      | Release a hold by cookie                                                   |
| `ProfileReleased`      | signal   | `u`      | A hold ended                                                               |

<!--markdownlint-enable MD013-->

Writing `ActiveProfile` requires `dev.notashelf.watt.set-profile`; `HoldProfile`
requires `dev.notashelf.watt.hold-profile`. While holds exist, `power-saver`
takes precedence over `performance`. A hold ends when released, when its owner
disconnects from D-Bus, or when `ActiveProfile` is written.

## Setting Restoration

When a rule stops managing a setting or the daemon shuts down cleanly, Watt
restores the value read before its first write unless another program modified
it since. Failed restorations are reported and retried on later polls. Watt
refuses to write a setting whose original value it cannot read.

`hdparm` changes are not restored. Closing the DMA latency file descriptor
releases Watt's request. Crashes, `SIGKILL` and reboots skip shutdown
restoration. Hotplug behavior is covered in
[Hardware Changes](hardware.md#hardware-changes).

## Profile State

Watt persists the preferred profile only when `WATT_STATE_PATH` is set. Without
it, every start uses `balanced`. The NixOS module sets it to
`/var/lib/watt/profile.toml`. Holds, applied settings, original values, errors
and telemetry are not persisted, so a restart drops holds and a crash leaves
changed settings in place.

```toml
version = 1
profile = "power-saver"
```

Saves write a `0600` temporary file in the same directory (creating it if
needed), sync and rename. If any step before the rename fails, the old file
remains intact and the profile change returns an error.

A missing file means `balanced`. Unreadable, invalid, unknown-field,
unknown-profile or newer-version files (above `1`) log a warning, fall back to
`balanced`, and remain untouched until the next profile change replaces them.
Migrations are forward-only: files without `version` load as version `0` and are
rewritten in the current version on the next save.

## Troubleshooting

Use the commands under [Daemon Commands](#daemon-commands) (with `--json` for
scripts):

- `watt config status` fails to connect: the daemon is not running, or the D-Bus
  policy from [Installing Without NixOS](#installing-without-nixos) is missing.
- `watt config errors`: up to 32 current runtime errors (`context: message`,
  also logged), clearing once an operation succeeds or is no longer requested.
- `watt config settings`: check verification status (see
  [D-Bus API](#d-bus-api)) and the owning rule. A requested setting can be
  absent if the control already holds that value and Watt does not own it; run
  `watt config capabilities` to inspect discovered controls.
- `watt config polling`: check whether `cpu-usage-since` and
  `load-average-since` windows have enough samples; otherwise those expressions
  are unavailable.
- `PerformanceDegraded` reasons are listed under [D-Bus API](#d-bus-api).
- Access-denied on `reload` or `profile set`: polkit rejected the request;
  verify the policy file is installed and permits the caller.
