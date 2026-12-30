# sunrise-crates

Clean-room Rust plugin for Sunrise servers built for the Sunrise plugin SDK 8.2.0.

## Clean-room provenance

This is a clean-room Rust implementation with zero upstream Java code. Nothing is copied,
translated, linked, or vendored from any Java plugin; the crate is written from scratch against
the Sunrise SDK.

## Overview

Virtual and physical keys, weighted loot tables, preview, broadcast announcements, open history,
physical block bindings with preview/open, guaranteed pity counter, bulk open, reroll, and `/crate`.

## Building and testing

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
sunrise-plugin check .
```

The plugin declares `#![forbid(unsafe_code)]` and exports an admin panel snapshot JSON.
