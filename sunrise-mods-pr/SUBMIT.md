# Submitting the Sunrise plugins to `sunrise-org/sunrise-mods`

All 23 registrations are prepared under [`registry/repositories/`](./registry/repositories/), one `<numeric-id>.toml` per GitHub repository (registry v2 repository-only format). No upstream PR has been opened yet — follow the steps below.

## Step 1 — Repository-only registration PR

1. Fork [`sunrise-org/sunrise-mods`](https://github.com/sunrise-org/sunrise-mods).
2. Copy every `registry/repositories/*.toml` from this directory into your fork's `registry/repositories/`.
3. Commit with DCO sign-off (`git commit -s`) and push your branch.
4. Open a PR to `sunrise-org/sunrise-mods` registering all 23 repositories.

The registry app exempts repository-only registrations (a single `[[registrant]]` and no legacy `[[package]]` list), so these files pass validation without package entries.

## Step 2 — Publish a release tag from each plugin repo

Once the registration PR is merged, push a new `v*` tag (for example `v0.1.2` or `v0.1.1`) to any of the 23 plugin repositories.

Each plugin repo's `.github/workflows/sunrise-release.yml` calls `sunrise-org/sunrise-mods/.github/workflows/release.yml@release-v1`, which signs the source package plus `page.toml`, `icon.png`, and `page/overview.png`. The `sunrise-mods` watcher then automatically opens the project/release PR for that repo.

## Step 3 — Optional Collections PR

Once the watcher assigns the 8-character project IDs, you may open a Collections PR grouping the plugins into:

- **Sunrise SMP Core** — the 13 core SMP plugins
- **Sunrise Modded-Server Ops Suite** — the 5 production/modded-server ops plugins

## Repository registrations

| Repo | Numeric repo ID | Target collection |
| --- | --- | --- |
| `darkliro/sunrise-coreprotect` | `1491991340` | Sunrise SMP Core |
| `darkliro/sunrise-worldedit` | `1489428646` | Sunrise SMP Core |
| `darkliro/sunrise-worldguard` | `1499275994` | Sunrise SMP Core |
| `darkliro/sunrise-essentials` | `1499275869` | Sunrise SMP Core |
| `darkliro/sunrise-vault` | `1491840808` | Sunrise SMP Core |
| `darkliro/sunrise-claims` | `1491841450` | Sunrise SMP Core |
| `darkliro/sunrise-tab` | `1491841138` | Sunrise SMP Core |
| `darkliro/sunrise-multiverse` | `1491841022` | Sunrise SMP Core |
| `darkliro/sunrise-menus` | `1491841544` | Sunrise SMP Core |
| `darkliro/sunrise-papi` | `1500442361` | Sunrise SMP Core |
| `darkliro/sunrise-chunky` | `1491841256` | Sunrise SMP Core |
| `darkliro/sunrise-perms` | `1500442267` | Sunrise SMP Core |
| `darkliro/sunrise-moderation` | `1500458903` | Sunrise SMP Core |
| `darkliro/sunrise-spark` | `1501012618` | Sunrise Modded-Server Ops Suite |
| `darkliro/sunrise-chunkloaders` | `1501018911` | Sunrise Modded-Server Ops Suite |
| `darkliro/sunrise-banitem` | `1501018078` | Sunrise Modded-Server Ops Suite |
| `darkliro/sunrise-clearlag` | `1501025947` | Sunrise Modded-Server Ops Suite |
| `darkliro/sunrise-backups` | `1501019818` | Sunrise Modded-Server Ops Suite |
| `darkliro/sunrise-chat` | `1514980652` | Sunrise P0 Expansion |
| `darkliro/sunrise-watchtower` | `1514980060` | Sunrise P0 Expansion |
| `darkliro/sunrise-market` | `1514992946` | Sunrise P0 Expansion |
| `darkliro/sunrise-combatlog` | `1514989955` | Sunrise P0 Expansion |
| `darkliro/sunrise-miningworlds` | `1515004416` | Sunrise P0 Expansion |
