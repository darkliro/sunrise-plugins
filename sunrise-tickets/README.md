# sunrise-tickets

Clean-room Rust plugin for Sunrise servers built for the Sunrise plugin SDK 8.2.0.

## Clean-room provenance

This is a clean-room Rust implementation with zero upstream Java code. Nothing is copied,
translated, linked, or vendored from any Java plugin; the crate is written from scratch against
the Sunrise SDK.

## Overview

In-game support tickets with staff triage priority, status workflow and panel snapshot export.

## Features

- Player support tickets with validation, per-player open-ticket limits and monotonic ids
- Status workflow `open`, `claimed`, `closed` plus reopen counts and closed-by tracking
- Staff triage through priority levels `low`, `normal`, `high` and `urgent`
- Staff claiming, owner/staff comments and list filtering by status
- `/ticket create|list|view|claim|priority|comment|close|reopen`
- `sunrise-panel` snapshot JSON export containing aggregate metrics only, zero secrets

## Building and testing

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
sunrise-plugin check .
```

The plugin declares `#![forbid(unsafe_code)]` and exports an admin panel snapshot JSON.
