# sunrise-clans

Clean-room Rust plugin for Sunrise servers built for the Sunrise plugin SDK 8.2.0.

## Clean-room provenance

This is a clean-room Rust implementation with zero upstream Java code. Nothing is copied,
translated, linked, or vendored from any Java plugin; the crate is written from scratch against
the Sunrise SDK.

## Overview

Clans with create and disband, Leader/Officer/Member roles and configurable rank permissions, invites, kick, promote/demote, leadership transfer, clan chat (`/clan chat` and `/c`), allies/rivals, friendly-fire toggle, tags, homes, kills/deaths/KDR and clan leveling, a leaderboard, PAPI placeholders (`%clan_tag%`, `%clan_name%`, `%clan_role%`), and a shared bank with crash-safe atomic persistence.

## Building and testing

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
sunrise-plugin check .
```

The plugin declares `#![forbid(unsafe_code)]` and exports a redacted admin panel snapshot JSON.
