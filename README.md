# Tmail

[![Listed on Rustyard](https://rustyard.store/badge.svg)](https://rustyard.store/apps/tmail/)

A Gmail-inspired, keyboard-first terminal email client built in Rust with
Ratatui, backed by the [Himalaya CLI](https://pimalaya.org) for all mail
protocols, accounts, and credentials.

Tmail 1.0 targets **Himalaya 3.x**. It is not compatible with the 2.x CLI:
upgrade Himalaya and run `tmail --migrate` once to split a legacy shared
configuration (see [Upgrading](#upgrading-from-tmail-010--himalaya-2x)).

## AI disclaimer 
Initial planning was performed with ChatGPT. 99.9% of the code was written by GLM-5.3-Flash. 
Design mockups were created in Open Design using GLM-5.3-Flash.

## Upgrading from Tmail 0.10 / Himalaya 2.x

Himalaya 3 refuses the `[tmail]` root table that 2.x tolerated, and Tmail
1.0 reads its own settings from `~/.config/tmail/config.toml`. Move an old
shared configuration once:

```sh
tmail --migrate [path/to/old-himalaya-config.toml]
```

The command moves `[tmail]` into its own file, leaves the Himalaya file
account-only, backs both up as `*.before-tmail-migrate`, and pins a
non-default Himalaya location in `[tmail].himalaya_config`. Startup refuses
a still-shared file and names the command. See
[Configuration](docs/configuration.md#which-files-are-loaded).

## Quick start

```sh
tmail --configure            # set up your account in-app (will be started automatically if you don't have config)
tmail                        # start reading mail
tmail --debug                # start tmail with file debug logging (see below)
```

See [docs/installation.md](docs/installation.md) for details.

## Documentation

- [Installation](docs/installation.md) — Homebrew / from source, requirements, running
- [Configuration](docs/configuration.md) — the two config files, all `[tmail]` options, migration, theming, startup validation
- [Account wizard](docs/account-wizard.md) — in-app account setup and credential storage
- [Features](docs/features.md) — external editor, cache, bulk selection, search, mouse
- [Known limitations](docs/limitations.md) — v1 scope and backend-specific caveats
- [Development](docs/development.md) — module map, build/test commands, repository layout
- [Keyboard shortcuts](docs/shortcusts.md) — the default keybindings
- [Architecture](docs/architecture.md) — module layers and data flow

Config examples: [`config.example.toml`](config.example.toml) for Tmail's
own settings and [`himalaya.example.toml`](himalaya.example.toml) for the
Himalaya account block.
