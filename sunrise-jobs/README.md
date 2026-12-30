# sunrise-jobs

Clean-room Rust plugin for Sunrise servers built for the Sunrise plugin SDK 8.2.0.

## Clean-room provenance

This is a clean-room Rust implementation with zero upstream Java code. Nothing is copied,
translated, linked, or vendored from any Java plugin; the crate is written from scratch against
the Sunrise SDK.

## Overview

Jobs (Miner, Woodcutter, Hunter, Farmer, Builder, Fisher, Enchanter) with payouts, job levels,
multi-job limits, global and per-job XP/money boosters, anti-farm rate limits, furnace/brewing/
enchanting/fishing hooks, `/jobs`, `/jobs top` and PAPI placeholders (`%jobs_*%`).

## Building and testing

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
sunrise-plugin check .
```

The plugin declares `#![forbid(unsafe_code)]` and exports an admin panel snapshot JSON.
