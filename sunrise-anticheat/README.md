# sunrise-anticheat

Clean-room Rust plugin for Sunrise servers built for the Sunrise plugin SDK 8.2.0.

## Clean-room provenance

This is a clean-room Rust implementation with zero upstream Java code. Nothing is copied,
translated, linked, or vendored from any Java plugin; the crate is written from scratch against
the Sunrise SDK.

## Overview

Deterministic movement and combat checks with violation levels, decay, staff alerts, progressive actions and `/ac`.

## Features

- Deterministic movement checks: speed, fly, no-fall, timer and packet-flood
- Deterministic combat checks: reach, killaura angle and autoclicker CPS
- Per-player violation levels with deterministic interval decay
- Progressive warn, kick and ban thresholds issued once per tier
- Staff alert toggle, pending alert queue and /ac status, vl, reset, alerts, takealerts and export
- sunrise-panel snapshot JSON export with aggregate metrics and zero secrets

## Security

- Panel snapshots expose aggregate metrics only; player names never appear.

## Building and testing

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
sunrise-plugin check .
```

The plugin declares `#![forbid(unsafe_code)]` and exports a redacted admin panel snapshot JSON.
