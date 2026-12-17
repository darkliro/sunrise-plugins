# Sunrise Plugins Catalog

Central catalog for the official Sunrise native plugins. Machine-readable metadata for every plugin lives in [`catalog.json`](./catalog.json).

## Plugins

| Plugin | Category | Description | Version | Download |
| --- | --- | --- | --- | --- |
| [sunrise-coreprotect](https://github.com/darkliro/sunrise-coreprotect) | logging | Clean-room block logging, inspection, rollback & restore (CoreProtect-compatible) | 0.1.0 | [.smod](https://github.com/darkliro/sunrise-coreprotect/releases/download/v0.1.0/sunrise-coreprotect.smod) |
| [sunrise-worldedit](https://github.com/darkliro/sunrise-worldedit) | building | Clean-room world editing, selections, schematics & brushes (WorldEdit-compatible) | 0.1.0 | [.smod](https://github.com/darkliro/sunrise-worldedit/releases/download/v0.1.0/sunrise-worldedit.smod) |
| [sunrise-worldguard](https://github.com/darkliro/sunrise-worldguard) | protection | Clean-room region protection & flags (WorldGuard-compatible) | 0.1.0 | [.smod](https://github.com/darkliro/sunrise-worldguard/releases/download/v0.1.0/sunrise-worldguard.smod) |
| [sunrise-essentials](https://github.com/darkliro/sunrise-essentials) | general | Clean-room core server commands, homes, warps & kits (EssentialsX-compatible) | 0.1.0 | [.smod](https://github.com/darkliro/sunrise-essentials/releases/download/v0.1.0/sunrise-essentials.smod) |
| [sunrise-vault](https://github.com/darkliro/sunrise-vault) | economy | Clean-room economy & service bridge API (Vault-compatible) | 0.1.0 | [.smod](https://github.com/darkliro/sunrise-vault/releases/download/v0.1.0/sunrise-vault.smod) |
| [sunrise-claims](https://github.com/darkliro/sunrise-claims) | protection | Clean-room land claiming & trust management (GriefPrevention-compatible) | 0.1.0 | [.smod](https://github.com/darkliro/sunrise-claims/releases/download/v0.1.0/sunrise-claims.smod) |
| [sunrise-tab](https://github.com/darkliro/sunrise-tab) | ui | Clean-room tablist, header/footer & scoreboard formatting (TAB-compatible) | 0.1.0 | [.smod](https://github.com/darkliro/sunrise-tab/releases/download/v0.1.0/sunrise-tab.smod) |
| [sunrise-multiverse](https://github.com/darkliro/sunrise-multiverse) | world | Clean-room multi-world management & teleportation (Multiverse-Core-compatible) | 0.1.0 | [.smod](https://github.com/darkliro/sunrise-multiverse/releases/download/v0.1.0/sunrise-multiverse.smod) |
| [sunrise-menus](https://github.com/darkliro/sunrise-menus) | ui | Clean-room inventory GUI menus (DeluxeMenus-compatible) | 0.1.0 | [.smod](https://github.com/darkliro/sunrise-menus/releases/download/v0.1.0/sunrise-menus.smod) |
| [sunrise-papi](https://github.com/darkliro/sunrise-papi) | api | Clean-room placeholder expansion engine (PlaceholderAPI-compatible) | 0.1.0 | [.smod](https://github.com/darkliro/sunrise-papi/releases/download/v0.1.0/sunrise-papi.smod) |
| [sunrise-chunky](https://github.com/darkliro/sunrise-chunky) | world | Clean-room chunk pre-generation (Chunky-compatible) | 0.1.0 | [.smod](https://github.com/darkliro/sunrise-chunky/releases/download/v0.1.0/sunrise-chunky.smod) |
| [sunrise-perms](https://github.com/darkliro/sunrise-perms) | permissions | Clean-room permissions, groups, inheritance & meta (LuckPerms-compatible) | 0.1.0 | [.smod](https://github.com/darkliro/sunrise-perms/releases/download/v0.1.0/sunrise-perms.smod) |
| [sunrise-moderation](https://github.com/darkliro/sunrise-moderation) | moderation | Clean-room bans, tempbans, mutes, warns, kicks & history (LiteBans-compatible) | 0.1.0 | [.smod](https://github.com/darkliro/sunrise-moderation/releases/download/v0.1.0/sunrise-moderation.smod) |

## Compatibility

- **Schema version:** 1
- **SDK:** `v8.1.2` (every plugin is built against `sdk_tag: "v8.1.2"`)
- **API:** `0.2`
- **License:** PolyForm-Shield-1.0.0

Plugins are built against the Sunrise SDK (`v8.1.2`) and require the matching Sunrise server API (`0.2`). For the compatibility layer that lets the Sunrise SDK run against the mod platform, see [sunrise-sdk-bridge `v0.7.1`](https://github.com/darkliro/sunrise-sdk-bridge/tree/v0.7.1).

## Catalog Format

Each entry in `catalog.json` exposes:

- `id`, `name`, `category`, `description`
- `repo`, `version`, `tag`, `release_url`
- `smod_url`, `sha256`
- `sdk_tag`, `api`, `license`

Verify a downloaded plugin with:

```bash
sha256sum sunrise-coreprotect.smod
```
