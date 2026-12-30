# sunrise-skills

Clean-room Rust plugin for Sunrise servers built for the Sunrise plugin SDK 8.2.0.

## Clean-room provenance

This is a clean-room Rust implementation with zero upstream Java code. Nothing is copied,
translated, linked, or vendored from any Java plugin; the crate is written from scratch against
the Sunrise SDK.

## Overview

RPG skills (Mining, Woodcutting, Combat, Archery, Herbalism, Fishing) with XP curves, levels,
active and passive perks, active abilities (Super Breaker, Tree Feller, Giga Drill, Berserk) with
cooldowns, XP-sharing parties, `/skills`, `/party` and `/mctop` leaderboards, and PAPI placeholders
(`%skills_*%`).

## Building and testing

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
sunrise-plugin check .
```

The plugin declares `#![forbid(unsafe_code)]` and exports an admin panel snapshot JSON.
