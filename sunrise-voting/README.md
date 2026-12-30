# sunrise-voting

Clean-room Rust plugin for Sunrise servers built for the Sunrise plugin SDK 8.2.0.

## Clean-room provenance

This is a clean-room Rust implementation with zero upstream Java code. Nothing is copied,
translated, linked, or vendored from any Java plugin; the crate is written from scratch against
the Sunrise SDK.

## Overview

NuVotifier-compatible vote intake with HMAC-SHA256 verification, configurable rewards, per-player
streaks, a global vote-party counter, `/vote` and `/votetop`.

## Security

- The HMAC secret is loaded from a `0600` regular non-symlink file and fails closed otherwise.
- The secret is redacted in `Debug` output and never appears in logs or panel snapshots.
- Signatures are verified in constant time, timestamps are skew-checked and nonces are tracked to
  reject replays. Request bodies are capped and HTTPS is enforced.

## Building and testing

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
sunrise-plugin check .
```

The plugin declares `#![forbid(unsafe_code)]` and exports a redacted admin panel snapshot JSON.
