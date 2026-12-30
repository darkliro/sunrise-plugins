# sunrise-holograms

Clean-room Rust plugin for Sunrise servers built for the Sunrise plugin SDK 8.2.0.

## Clean-room provenance

This is a clean-room Rust implementation with zero upstream Java code. Nothing is copied,
translated, linked, or vendored from any Java plugin; the crate is written from scratch against
the Sunrise SDK.

## Overview

Persistent multi-line and paginated holograms with placeholder support, world coordinates and `/holo`.

## Features

- Multi-line holograms with configurable line pagination and page navigation
- World and coordinate placement with validation and move support
- `sunrise-papi` placeholder expansion through the SDK placeholder resolver
- `/holo create|remove|list|info|move|lines|page|next|prev|show|hide|export`
- JSON export and import for hologram persistence
- Admin panel snapshot JSON with aggregate metrics and no secrets

## Building and testing

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
sunrise-plugin check .
```

The plugin declares `#![forbid(unsafe_code)]` and exports an admin panel snapshot JSON.
