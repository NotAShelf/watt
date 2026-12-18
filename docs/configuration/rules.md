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

CPU: `{ cpu-usage-since = "<duration>" }`, `"$cpu-usage-volatility"`,
`"$cpu-temperature"`, `"$cpu-temperature-volatility"`, `"$cpu-idle-seconds"`,
`"$cpu-frequency-maximum"`, `"$cpu-frequency-minimum"`,
`"$cpu-scaling-maximum"`, `"%cpu-core-count"`, `"?frequency-available"`,
`"?turbo-available"`.

Power: `"?discharging"`, `"%power-supply-charge"`,
`"%power-supply-discharge-rate"`, `"$battery-cycles"`, `"%battery-health"`,
`{ battery-cycles-for = "BAT0" }`, `{ battery-health-for = "BAT0" }`,
`"$power-profile-preference"`.

System: `{ load-average-since = "<duration>" }`, `"$hour-of-day"`,
`"?lid-closed"`, `"?virtual-machine"`.

Measurement notes:

- `cpu-usage-since` averages CPU utilization between polls; `load-average-since`
  averages the kernel's one-minute load average. A single recent sample is
  enough; a zero-length window is unavailable. Watt retains the last 100 samples
  (49 minutes 30 seconds at the slowest 30-second adaptive cadence), so longer
  windows average available history. Use `watt config polling` to inspect
  cadence and sample counts (see [D-Bus API](administration.md#d-bus-api)).
- Volatility is the mean absolute change between consecutive samples over the
  last five minutes (a fraction for usage, degrees Celsius for temperature).
- `$cpu-idle-seconds` tracks inferred CPU inactivity, not keyboard, mouse or
  session idle time.
- `%power-supply-discharge-rate` is the fraction of battery capacity discharged
  per hour (`0.2` means 20% per hour), measured since charge last increased, and
  requires at least two samples.
- `?discharging` is true when a non-peripheral battery reports `Discharging`.
  Charge and discharge-rate history can still include peripheral batteries.

### Predicates and fallbacks

Predicates take a single string (`{ <name> = "<value>" }`):
`is-governor-available`, `is-energy-performance-preference-available`,
`is-energy-perf-bias-available`, `is-platform-profile-available`,
`is-driver-loaded`, `is-battery-available`, `is-chassis-type`.

Fallbacks take a list (`{ <name> = ["..."] }`) and return the first advertised
value: `first-available-governor`,
`first-available-energy-performance-preference`,
`first-available-energy-perf-bias`, `first-available-platform-profile`.

### Operators and conditionals

```toml
# Comparisons
{ is-less-than = 80.0, value = "$cpu-temperature" }
{ is-more-than = 0.8, value = { cpu-usage-since = "2sec" } }
{ is-equal = 12.0, value = "$hour-of-day", leeway = 0.5 }

# Arithmetic (plus, minus, multiply, divide, power)
{ value = "$cpu-frequency-maximum", multiply = 0.65 }

# Logic and bounds
{ all = [...] }
{ any = [...] }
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
