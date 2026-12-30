# sunrise-chunkloaders

Clean-room Rust plugin for Sunrise servers built for the Sunrise plugin SDK 8.2.0.

## Clean-room provenance

This is a clean-room Rust implementation with zero upstream Java code. Nothing is copied,
translated, linked, or vendored from any Java plugin; the crate is written from scratch against
the Sunrise SDK.

## Overview

Owner-bound forced chunk tickets with WorldLoad resync, quota rollback, freeze/unfreeze and `/cl`.

## Features

- Persistent forced chunk loaders keyed by world and chunk coordinates
- Optional duration and fuel budgets with automatic expiry on the scheduled tick task
- Owner tracking with offline-owner expiry (configurable grace period)
- Global `max_loaders`, per-world `max_per_world` and per-world cap overrides
- Automatic WorldLoad resync and WorldUnload cleanup for persisted loaders
- Per-loader and global freeze/unfreeze that protect loaded chunks from removal
- `/cl status|list|top|inspect|border|tp|add|remove|fuel|purge|freeze|unfreeze|reload`
- Border preview and inspection with owner, expiry and fuel details
- PlaceholderAPI expansion (`%chunkloaders_count%`, `%chunkloaders_active%`,
  `%chunkloaders_frozen%`, `%chunkloaders_max%`, `%chunkloaders_owned%`,
  `%chunkloaders_world_<world>%`)
- Sunrise admin panel descriptor with loader table, quota metrics and recent actions
- Crash-safe atomic JSON persistence under the confined plugin data directory

## Commands

Root command `/cl`, alias `/chunkloaders`, permission `sunrise.chunkloaders.admin`.

- `/cl status` — quota, active tickets, freeze state and resync counters
- `/cl list [world]` — list persisted loaders
- `/cl top [limit]` — show the top forced loaders with active/frozen visibility
- `/cl inspect <world> <x> <z>` — detailed owner, freeze, expiry and fuel status
- `/cl border <world> <x> <z> [player]` — preview chunk block borders and teleport center
- `/cl tp <world> <x> <z> [player]` — teleport to the loader chunk center
- `/cl add <world> <x> <z> [label] [duration=secs] [fuel=secs] [owner=player]` — acquire a loader
- `/cl remove <world> <x> <z>` — release a loader and its ticket (refused while frozen)
- `/cl fuel <world> <x> <z> <seconds>` — refill a loader fuel budget
- `/cl purge [world]` — remove all non-frozen loaders (optionally in one world)
- `/cl freeze <world> <x> <z>` / `/cl unfreeze <world> <x> <z>` — freeze one loader
- `/cl freeze all` / `/cl unfreeze all` — freeze or unfreeze every loader
- `/cl reload` — reload `chunkloaders.toml`

## Building and testing

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
sunrise-plugin check .
```

The plugin declares `#![forbid(unsafe_code)]` and writes state through a confined data directory.
