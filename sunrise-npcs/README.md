# sunrise-npcs

Clean-room Rust plugin for Sunrise servers built for the Sunrise plugin SDK 8.2.0.

## Clean-room provenance

This is a clean-room Rust implementation with zero upstream Java code. Nothing is copied,
translated, linked, or vendored from any Java plugin; the crate is written from scratch against
the Sunrise SDK.

## Overview

Interactive NPCs with skin and pose metadata, dialogue lines, click-to-run commands and `/npc`.

## Features

- NPC records with entity type, display name, world and coordinates
- Skin texture and classic/slim model metadata plus selectable poses
- Multi-line dialogue with `{player}` substitution
- Click-to-run commands attached to each NPC with bounded command lists
- `/npc create|remove|list|info|skin|pose|dialogue|command|clearcommands|move|show|hide|interact`
- Admin panel snapshot JSON with aggregate counts and no secrets

## Building and testing

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
sunrise-plugin check .
```

The plugin declares `#![forbid(unsafe_code)]` and exports an admin panel snapshot JSON.
