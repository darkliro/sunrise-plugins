# sunrise-mail

Clean-room Rust plugin for Sunrise servers built for the Sunrise plugin SDK 8.2.0.

## Clean-room provenance

This is a clean-room Rust implementation with zero upstream Java code. Nothing is copied,
translated, linked, or vendored from any Java plugin; the crate is written from scratch against
the Sunrise SDK.

## Overview

Offline player mail inbox with send, reply, paginated/searchable/filterable inbox, read, delete, clear, admin sendall and group/permission broadcast, item and Vault escrow money attachments with atomic single-claim anti-dupe, automatic expiration with attachment return, anti-spam rate limiting, unread join notices, periodic scheduled server announcements and crash-safe atomic persistence.

## Building and testing

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
sunrise-plugin check .
```

The plugin declares `#![forbid(unsafe_code)]` and exports a redacted admin panel snapshot JSON.
