# sunrise-customitems

Clean-room Rust plugin for Sunrise servers built for the Sunrise plugin SDK 8.2.0.

## Clean-room provenance

This is a clean-room Rust implementation with zero upstream Java code. Nothing is copied,
translated, linked, or vendored from any Java plugin; the crate is written from scratch against
the Sunrise SDK.

## Overview

Namespaced custom item and block registry with recipes, deterministic pack manifest and `/citem`.

## Features

- Namespaced custom item and block registry with validation and limits
- CustomModelData, display name, lore, enchantments, attributes and durability
- Shaped and shapeless crafting recipe definitions validated against patterns
- Deterministic resource-pack manifest with SHA-256 digest over sorted files
- /citem give, list and reload commands backed by server config reload
- sunrise-panel snapshot JSON export with aggregate metrics and zero secrets

## Security

- Panel snapshots expose aggregate metrics and the pack digest only; item names and lore never appear.

## Building and testing

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
sunrise-plugin check .
```

The plugin declares `#![forbid(unsafe_code)]` and exports a redacted admin panel snapshot JSON.
