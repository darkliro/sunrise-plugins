# sunrise-discord

Clean-room Rust plugin for Sunrise servers built for the Sunrise plugin SDK 8.2.0.

## Clean-room provenance

This is a clean-room Rust implementation with zero upstream Java code. Nothing is copied,
translated, linked, or vendored from any Java plugin; the crate is written from scratch against
the Sunrise SDK.

## Overview

Bidirectional Discord chat bridge with off-tick HTTPS webhook delivery, join, leave, death and advancement alerts, chat relay, a staff console channel, /discord link codes and crash-safe atomic links/config persistence. Credentials are loaded fail-closed from a 0600 regular non-symlink file and are redacted from logs and snapshots.

## Building and testing

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
sunrise-plugin check .
```

The plugin declares `#![forbid(unsafe_code)]` and exports a redacted admin panel snapshot JSON.
