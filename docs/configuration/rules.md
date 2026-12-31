# Rules and expressions

## Rule Structure

<!--markdownlint-disable MD013-->

```toml
[[rule]]
name = "battery-low-power"
priority = 50
if.all = ["?discharging", { is-less-than = 0.5, value = "%power-supply-charge" }]

cpu.governor = { first-available-governor = ["powersave", "schedutil"] }
cpu.turbo = { if = "?turbo-available", then = false }
power.platform-profile = { first-available-platform-profile = ["low-power", "quiet"] }
usb.autosuspend = true
```

<!--markdownlint-enable MD013-->

If `if` is omitted, the rule always matches. `priority` is a `u16` (`0` to
`65535`).

## Expressions

Both `if` conditions and action values accept expressions alongside TOML
booleans, numbers, strings and lists. If an action returns no value, that field
stays unset so a lower-priority rule can set it. If a condition or action fails
to evaluate (including arithmetic producing NaN or infinity), Watt records the
error and skips the rule.

### System state

CPU variables and queries:

- `{ cpu-usage-since = "<duration>" }`: average CPU utilization over a window
- `"$cpu-usage-volatility"`: 5-minute usage volatility (fraction)
- `"$cpu-temperature"`: current CPU temperature in degrees Celsius
- `"$cpu-temperature-volatility"`: 5-minute temperature volatility (°C)
- `"$cpu-idle-seconds"`: inferred CPU inactivity in seconds
- `"$cpu-frequency-maximum"`: maximum available CPU frequency in MHz
- `"$cpu-frequency-minimum"`: minimum available CPU frequency in MHz
- `"$cpu-scaling-maximum"`: current scaling maximum in MHz
- `"%cpu-core-count"`: discovered logical CPU count
- `"?frequency-available"`: whether frequency scaling controls exist
- `"?turbo-available"`: whether turbo/boost control exists

Power variables and queries:

- `"?discharging"`: true when a non-peripheral battery reports `Discharging`
- `"%power-supply-charge"`: aggregate battery charge fraction
- `"%power-supply-discharge-rate"`: fraction of capacity discharged per hour
- `"$battery-cycles"`, `{ battery-cycles-for = "BAT0" }`: battery cycle count
- `"%battery-health"`, `{ battery-health-for = "BAT0" }`: battery health fraction
- `"$power-profile-preference"`: the effective profile, `performance`,
  `balanced` or `power-saver`, as chosen over D-Bus and adjusted by holds.
  The built-in configuration acts on it with `power-saver-profile` and
  `performance-profile`; `balanced` leaves the automatic rules in charge.

System variables and queries:

- `{ load-average-since = "<duration>" }`: average 1-minute load over a window
- `"$hour-of-day"`: local hour of day
- `"?lid-closed"`: whether the laptop lid is closed
- `"?virtual-machine"`: whether Watt detects a virtual machine

A few caveats worth knowing:

- `cpu-usage-since` averages CPU utilization between polls, while
  `load-average-since` averages the kernel's one-minute load average. A single
  recent sample is enough, and a zero-length window is unavailable. Watt keeps
  the last 100 samples (49 minutes 30 seconds at the slowest 30-second adaptive
  cadence), so longer windows average whatever history is available. Use
  `watt config polling` to inspect cadence and sample counts (see
  [D-Bus API](administration.md#d-bus-api)).
- Volatility is the mean absolute change between consecutive samples over the
  last five minutes (a fraction for usage, degrees Celsius for temperature).
- `$cpu-idle-seconds` tracks inferred CPU inactivity, not keyboard, mouse or
  session idle time.
- `%power-supply-discharge-rate` is the fraction of battery capacity discharged
  per hour (`0.2` means 20% per hour), measured since charge last increased. It
  needs at least two samples.
- `?discharging` only checks non-peripheral batteries, but charge and
  discharge-rate history can still include peripheral batteries.

### Predicates and fallbacks

Predicates take a single string (`{ <name> = "<value>" }`):

- `is-governor-available`
- `is-energy-performance-preference-available`
- `is-energy-perf-bias-available`
- `is-platform-profile-available`
- `is-driver-loaded`
- `is-battery-available`
- `is-chassis-type`

Fallbacks take a list (`{ <name> = ["..."] }`) and return the first value the
system advertises:

- `first-available-governor`
- `first-available-energy-performance-preference`
- `first-available-energy-perf-bias`
- `first-available-platform-profile`

### Operators and conditionals

Comparisons:

```toml
{ is-less-than = 80.0, value = "$cpu-temperature" }
{ is-more-than = 0.8, value = { cpu-usage-since = "2sec" } }
{ is-equal = 12.0, value = "$hour-of-day", leeway = 0.5 }
{ is-equal = "performance", value = "$power-profile-preference" }
```

`is-equal` is true when the two numbers are strictly less than `leeway`
apart. Without `leeway`, two numbers must be equal exactly and two strings
must match. Comparing a number with a string, or giving `leeway` for strings,
is an error.

Arithmetic supports `plus`, `minus`, `multiply`, `divide` and `power`:

```toml
{ value = "$cpu-frequency-maximum", multiply = 0.65 }
```

Logic and bounds:

```toml
{ all = ["?discharging", { is-less-than = 0.5, value = "%power-supply-charge" }] }
{ any = ["?virtual-machine", { is-chassis-type = "desktop" }] }
{ not = "?discharging" }
{ minimum = ["$cpu-temperature", 80.0] }
{ maximum = ["$cpu-frequency-minimum", 1000.0] }
```

Conditionals use `if`, `then` and optional `else`:

<!--markdownlint-disable MD013-->

```toml
cpu.governor = { if.is-governor-available = "schedutil", then = "schedutil", else = "powersave" }
```

<!--markdownlint-enable MD013-->
