# sunrise-customitems

Clean-room Rust plugin for Sunrise servers built for the Sunrise plugin SDK 8.2.0.

## Clean-room provenance

This is a clean-room Rust implementation with zero upstream Java code. Nothing is copied,
translated, linked, or vendored from any Java plugin; the crate is written from scratch against
the Sunrise SDK.

## Overview

Namespaced custom item and block registry with recipes, durability, abilities, loot tables, deterministic resource-pack manifest and `/citem`.

## Features

- Namespaced custom item and block registry with validation, limits and bounded atomic persistence
- CustomModelData, display name, lore, enchantments, attributes and durability
- Shaped, shapeless, furnace and anvil recipes with pack JSON generation and resolution helpers
- Custom durability damage, material repair and anvil-style combine repair
- Right-click, hit and block-break abilities with cooldowns, commands and messages
- Deterministic custom mob/block loot tables with weighted rolls and death/break drops
- Deterministic resource-pack manifest with SHA-256 digest, CustomModelData item definitions and confined off-tick export
- /citem give, giveblock, list, recipes, loot, pack, reload and panel snapshot JSON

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
