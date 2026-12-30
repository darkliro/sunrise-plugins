# sunrise-webmap

Clean-room Rust plugin for Sunrise servers built for the Sunrise plugin SDK 8.2.0.

## Clean-room provenance

This is a clean-room Rust implementation with zero upstream Java code. Nothing is copied,
translated, linked, or vendored from any Java plugin; the crate is written from scratch against
the Sunrise SDK.

## Overview

Per-world tile index, zoom pyramid, live markers, vanish-aware player pins, bounded HTTP JSON API and `/webmap`.

## Features

- Per-world tile metadata with top-down and isometric palettes and floor-correct region math
- Dirty tile queue with an incremental off-tick JSONL journal, crash replay, dedupe and flush
- Zoom pyramid z0-z4 with dirty propagation and per-level tile views
- Named spawn, warp, claim and custom markers plus live WorldGuard/Claims/Homes/Warps/Players markers
- Online player pins that respect vanish and hidden flags
- Bounded read-only HTTP/JSON endpoint with CORS, token auth, rate limiting and path confinement
- /webmap status, markers, addmarker, delmarker, players, live, zoom, dirty, flush, export, exporttile and reload
- sunrise-panel snapshot JSON export with aggregate metrics and zero secrets

## Security

- Panel snapshots expose aggregate metrics only; world, marker and player strings never appear.
- HTTP requests and responses are byte-bounded; tile file reads stay inside the confined data directory.

## Building and testing

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
sunrise-plugin check .
```

The plugin declares `#![forbid(unsafe_code)]` and exports a redacted admin panel snapshot JSON.
