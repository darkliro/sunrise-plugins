# sunrise-webmap

Clean-room Rust plugin for Sunrise servers built for the Sunrise plugin SDK 8.2.0.

## Clean-room provenance

This is a clean-room Rust implementation with zero upstream Java code. Nothing is copied,
translated, linked, or vendored from any Java plugin; the crate is written from scratch against
the Sunrise SDK.

## Overview

Per-world tile index, named markers, vanish-aware player pins and `/webmap`.

## Features

- Per-world tile metadata with 2D and isometric projections and floor-correct region math
- Dirty tile queue with dedupe and flush, plus world registration and tile limits
- Named spawn, warp, claim and custom markers with validation and CRUD
- Online player pins that respect vanish and hidden flags
- /webmap status, markers, addmarker, delmarker, players, dirty, flush and export
- sunrise-panel snapshot JSON export with aggregate metrics and zero secrets

## Security

- Panel snapshots expose aggregate metrics only; world, marker and player strings never appear.

## Building and testing

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
sunrise-plugin check .
```

The plugin declares `#![forbid(unsafe_code)]` and exports a redacted admin panel snapshot JSON.
