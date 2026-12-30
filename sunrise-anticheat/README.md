# sunrise-anticheat

Clean-room Rust plugin for Sunrise servers built for the Sunrise plugin SDK 8.2.0.

## Clean-room provenance

This is a clean-room Rust implementation with zero upstream Java code. Nothing is copied,
translated, linked, or vendored from any Java plugin; the crate is written from scratch against
the Sunrise SDK.

## Overview

Deterministic movement and combat checks with lag compensation, violation levels, decay, alerts, progressive actions and `/ac`.

## Features

- Movement checks: speed, fly, Jesus, no-fall, phase, timer and packet-flood
- Lag, TPS and ping compensation with bounded multipliers for movement and combat thresholds
- Combat checks: reach, killaura angle/CPS combination and autoclicker CPS
- Per-player violation levels with deterministic interval decay and configurable sanction thresholds
- Exempt permission, /ac alerts list/clear, /ac profile and audited manual warn/kick/ban actions
- Replay log and JSON exports for replay, alerts and combined audit logs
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
