# Configuring Watt

Configure Watt with TOML rules. Each `[[rule]]` requires a unique `name` and
`priority`, with an optional `if` condition and one or more action sections.

Watt evaluates matching rules from highest to lowest priority. The
highest-priority value wins for each setting, and lower-priority rules only fill
settings left unset.

## Configuration reference

- [Loading, verification and daemon administration](configuration/administration.md)
- [Rules and expressions](configuration/rules.md)
- [Actions and targets](configuration/actions.md)
- [Hardware support and changes](configuration/hardware.md)
