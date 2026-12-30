#![forbid(unsafe_code)]
//! `sunrise-chunkloaders`: persistent forced chunk tickets with WorldLoad resync,
//! quota rollback, freeze/unfreeze and `/cl` administration.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::actor::MessageSink;
use sunrise_plugin_sdk::admin_panel::{EvidenceRef, PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::brigadier::ArgumentType;
use sunrise_plugin_sdk::chunk_world::{ChunkTicketId, ChunkTicketOwner};
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::config::{ConfigStore, ScopedConfigStore};
use sunrise_plugin_sdk::event::EventPriority;
use sunrise_plugin_sdk::events::world::{WorldLoadEvent, WorldUnloadEvent};
use sunrise_plugin_sdk::folia::FoliaTaskId;
use sunrise_plugin_sdk::identity::{PlayerId, WorldId};
use sunrise_plugin_sdk::manager::{Plugin, PluginContext};
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{SdkResult, ServerContext};
use sunrise_plugin_sdk::spatial::{ChunkPos, Location};

use crate::config::{CONFIG_PATH, ChunkLoadersConfig, load_config, save_config};
use crate::storage::{atomic_write, confined_read_path, confined_write_path};

pub mod config;
pub mod placeholders;
pub mod storage;

pub const PLUGIN_NAME: &str = "sunrise-chunkloaders";
pub const COMMAND_NAME: &str = "cl";
pub const COMMAND_ALIAS: &str = "chunkloaders";
pub const ADMIN_PERMISSION: &str = "sunrise.chunkloaders.admin";
pub const PANEL_ID: &str = "sunrise-chunkloaders";
pub const STATE_FILE: &str = "chunkloaders-state.json";
const STATE_VERSION: u32 = 1;
const RECENT_LIMIT: usize = 32;
const MAX_WORLD_LEN: usize = 64;
const MAX_LABEL_LEN: usize = 64;
const MAX_CHUNK_COORD: i32 = 1_875_000;
const TICK_INTERVAL_TICKS: u64 = 20;

fn current_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LoaderKey {
    pub world: String,
    pub x: i32,
    pub z: i32,
}

impl LoaderKey {
    pub fn new(world: &str, x: i32, z: i32) -> Result<Self, String> {
        let world = normalize_world(world)?;
        let x = validate_coord(x)?;
        let z = validate_coord(z)?;
        Ok(Self { world, x, z })
    }
}

impl std::fmt::Display for LoaderKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {} {}", self.world, self.x, self.z)
    }
}

fn normalize_world(raw: &str) -> Result<String, String> {
    let world = raw.trim().to_ascii_lowercase();
    if world.is_empty() || world.len() > MAX_WORLD_LEN || world.chars().any(char::is_control) {
        return Err("world name must be 1-64 printable characters".to_owned());
    }
    Ok(world)
}

fn validate_coord(value: i32) -> Result<i32, String> {
    if i64::from(value).abs() > i64::from(MAX_CHUNK_COORD) {
        return Err(format!(
            "chunk coordinate {value} is outside ±{MAX_CHUNK_COORD}"
        ));
    }
    Ok(value)
}

fn normalize_label(raw: &str) -> Result<String, String> {
    let label = raw.trim();
    if label.chars().count() > MAX_LABEL_LEN || label.chars().any(char::is_control) {
        return Err(format!(
            "label must be at most {MAX_LABEL_LEN} single-line characters"
        ));
    }
    Ok(label.to_owned())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Loader {
    #[serde(default)]
    label: String,
    #[serde(default)]
    frozen: bool,
    #[serde(default)]
    created_at_ms: u64,
    #[serde(default)]
    owner: Option<PlayerId>,
    #[serde(default)]
    owner_name: String,
    #[serde(default)]
    expires_at_ms: Option<u64>,
    #[serde(default)]
    fuel_remaining_seconds: Option<u64>,
    #[serde(default)]
    last_fuel_tick_ms: u64,
    #[serde(default)]
    offline_since_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ChunkLoaderView {
    pub world: String,
    pub x: i32,
    pub z: i32,
    pub label: String,
    pub frozen: bool,
    pub active: bool,
    pub owner: Option<PlayerId>,
    pub owner_name: String,
    pub created_at_ms: u64,
    pub expires_at_ms: Option<u64>,
    pub fuel_remaining_seconds: Option<u64>,
    pub offline_since_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct StoredLoader {
    world: String,
    x: i32,
    z: i32,
    #[serde(default)]
    label: String,
    #[serde(default)]
    frozen: bool,
    #[serde(default)]
    created_at_ms: u64,
    #[serde(default)]
    owner: Option<u128>,
    #[serde(default)]
    owner_name: String,
    #[serde(default)]
    expires_at_ms: Option<u64>,
    #[serde(default)]
    fuel_remaining_seconds: Option<u64>,
    #[serde(default)]
    last_fuel_tick_ms: u64,
    #[serde(default)]
    offline_since_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct StoredState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    frozen_all: bool,
    #[serde(default)]
    loaders: Vec<StoredLoader>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ServiceStatus {
    pub config: ChunkLoadersConfig,
    pub loaders: usize,
    pub active_tickets: usize,
    pub frozen_loaders: usize,
    pub frozen_all: bool,
    pub resyncs: u64,
    pub rollbacks: u64,
    pub total_added: u64,
    pub total_removed: u64,
    pub expired_total: u64,
    pub fuel_refills_total: u64,
}

struct ServiceState {
    config: ChunkLoadersConfig,
    loaders: BTreeMap<LoaderKey, Loader>,
    active: BTreeMap<LoaderKey, ChunkTicketId>,
    frozen_all: bool,
    revision: u64,
    resyncs: u64,
    rollbacks: u64,
    total_added: u64,
    total_removed: u64,
    expired_total: u64,
    fuel_refills_total: u64,
    recent: Vec<String>,
}

fn record_recent(state: &mut ServiceState, line: String) {
    if state.recent.len() >= RECENT_LIMIT {
        state.recent.remove(0);
    }
    state.recent.push(line);
}

pub struct ChunkLoadersService {
    inner: Mutex<ServiceState>,
    owner: Mutex<Option<ChunkTicketOwner>>,
    data_dir: Mutex<Option<PathBuf>>,
    write_lock: Arc<Mutex<()>>,
    last_written_revision: Arc<Mutex<u64>>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl Default for ChunkLoadersService {
    fn default() -> Self {
        Self::new()
    }
}

impl ChunkLoadersService {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(ServiceState {
                config: ChunkLoadersConfig::default().normalized(),
                loaders: BTreeMap::new(),
                active: BTreeMap::new(),
                frozen_all: false,
                revision: 0,
                resyncs: 0,
                rollbacks: 0,
                total_added: 0,
                total_removed: 0,
                expired_total: 0,
                fuel_refills_total: 0,
                recent: Vec::new(),
            }),
            owner: Mutex::new(None),
            data_dir: Mutex::new(None),
            write_lock: Arc::new(Mutex::new(())),
            last_written_revision: Arc::new(Mutex::new(0)),
            clock: Arc::new(current_millis),
        }
    }

    #[must_use]
    pub fn with_clock(clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        let mut service = Self::new();
        service.clock = clock;
        service
    }

    fn now(&self) -> u64 {
        (self.clock)()
    }

    fn lock(&self) -> MutexGuard<'_, ServiceState> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn owner(&self) -> Option<ChunkTicketOwner> {
        self.owner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_host_binding(&self, owner: ChunkTicketOwner) {
        *self.owner.lock().unwrap_or_else(PoisonError::into_inner) = Some(owner);
    }

    pub fn clear_host_binding(&self) {
        *self.owner.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    #[must_use]
    pub fn config(&self) -> ChunkLoadersConfig {
        self.lock().config.clone()
    }

    pub fn replace_config(&self, config: ChunkLoadersConfig) {
        self.lock().config = config.normalized();
    }

    pub fn reload(&self, store: &dyn ConfigStore) -> SdkResult<ChunkLoadersConfig> {
        let config = load_config(store)?;
        self.replace_config(config.clone());
        Ok(config)
    }

    pub fn persist(&self, store: &dyn ConfigStore) -> SdkResult<()> {
        save_config(store, &self.config())
    }

    /// Sets the confined plugin data directory used to persist loaders.
    pub fn set_data_dir(&self, dir: PathBuf) {
        *self.data_dir.lock().unwrap_or_else(PoisonError::into_inner) = Some(dir);
    }

    fn state_snapshot(&self) -> Option<(PathBuf, u64, StoredState)> {
        let dir = self
            .data_dir
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()?;
        let state = self.lock();
        let loaders = state
            .loaders
            .iter()
            .map(|(key, loader)| StoredLoader {
                world: key.world.clone(),
                x: key.x,
                z: key.z,
                label: loader.label.clone(),
                frozen: loader.frozen,
                created_at_ms: loader.created_at_ms,
                owner: loader.owner.map(PlayerId::as_u128),
                owner_name: loader.owner_name.clone(),
                expires_at_ms: loader.expires_at_ms,
                fuel_remaining_seconds: loader.fuel_remaining_seconds,
                last_fuel_tick_ms: loader.last_fuel_tick_ms,
                offline_since_ms: loader.offline_since_ms,
            })
            .collect();
        Some((
            dir,
            state.revision,
            StoredState {
                version: STATE_VERSION,
                frozen_all: state.frozen_all,
                loaders,
            },
        ))
    }

    /// Restores persisted loaders and freeze flags after a crash or restart.
    pub fn load_state(&self) -> Result<bool, String> {
        let Some(dir) = self
            .data_dir
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        else {
            return Ok(false);
        };
        let path = confined_read_path(&dir, Path::new(STATE_FILE))
            .map_err(|err| format!("resolve {STATE_FILE}: {err}"))?;
        if !path.exists() {
            return Ok(false);
        }
        let bytes =
            std::fs::read(&path).map_err(|err| format!("read {}: {err}", path.display()))?;
        let stored: StoredState =
            serde_json::from_slice(&bytes).map_err(|err| format!("parse {STATE_FILE}: {err}"))?;
        if stored.version != STATE_VERSION {
            return Err(format!(
                "unsupported {STATE_FILE} version {} (expected {STATE_VERSION})",
                stored.version
            ));
        }
        let mut loaders = BTreeMap::new();
        for entry in stored.loaders {
            let key = LoaderKey::new(&entry.world, entry.x, entry.z)?;
            let label = normalize_label(&entry.label)?;
            loaders.insert(
                key,
                Loader {
                    label,
                    frozen: entry.frozen,
                    created_at_ms: entry.created_at_ms,
                    owner: entry.owner.map(PlayerId::new),
                    owner_name: entry.owner_name.trim().to_owned(),
                    expires_at_ms: entry.expires_at_ms,
                    fuel_remaining_seconds: entry.fuel_remaining_seconds,
                    last_fuel_tick_ms: if entry.last_fuel_tick_ms == 0 {
                        entry.created_at_ms
                    } else {
                        entry.last_fuel_tick_ms
                    },
                    offline_since_ms: entry.offline_since_ms,
                },
            );
        }
        let mut state = self.lock();
        state.loaders = loaders;
        state.frozen_all = stored.frozen_all;
        state.active.clear();
        state.revision = state.revision.saturating_add(1);
        Ok(true)
    }

    /// Atomically persists loaders and freeze flags without holding the state mutex.
    pub fn persist_state(&self) -> Result<(), String> {
        let Some((dir, revision, stored)) = self.state_snapshot() else {
            return Ok(());
        };
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut last = self
            .last_written_revision
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if revision < *last {
            return Ok(());
        }
        let result = write_state(&dir, &stored);
        if result.is_ok() {
            *last = revision;
        }
        result
    }

    /// Persists loaders on a background thread off the guild/event path.
    pub fn persist_state_async(&self) {
        let Some((dir, revision, stored)) = self.state_snapshot() else {
            return;
        };
        let write_lock = Arc::clone(&self.write_lock);
        let last_written = Arc::clone(&self.last_written_revision);
        std::thread::spawn(move || {
            let _guard = write_lock.lock().unwrap_or_else(PoisonError::into_inner);
            let mut last = last_written.lock().unwrap_or_else(PoisonError::into_inner);
            if revision < *last {
                return;
            }
            if write_state(&dir, &stored).is_ok() {
                *last = revision;
            }
        });
    }

    fn note_rollback(&self, detail: &str) {
        let mut state = self.lock();
        state.rollbacks = state.rollbacks.saturating_add(1);
        state.revision = state.revision.saturating_add(1);
        record_recent(&mut state, format!("rollback {detail}"));
    }

    #[must_use]
    pub fn status(&self) -> ServiceStatus {
        let state = self.lock();
        ServiceStatus {
            config: state.config.clone(),
            loaders: state.loaders.len(),
            active_tickets: state.active.len(),
            frozen_loaders: state
                .loaders
                .values()
                .filter(|loader| loader.frozen)
                .count(),
            frozen_all: state.frozen_all,
            resyncs: state.resyncs,
            rollbacks: state.rollbacks,
            total_added: state.total_added,
            total_removed: state.total_removed,
            expired_total: state.expired_total,
            fuel_refills_total: state.fuel_refills_total,
        }
    }

    #[must_use]
    pub fn loaders(&self) -> Vec<ChunkLoaderView> {
        let state = self.lock();
        state
            .loaders
            .iter()
            .map(|(key, loader)| ChunkLoaderView {
                world: key.world.clone(),
                x: key.x,
                z: key.z,
                label: loader.label.clone(),
                frozen: loader.frozen || state.frozen_all,
                active: state.active.contains_key(key),
                owner: loader.owner,
                owner_name: loader.owner_name.clone(),
                created_at_ms: loader.created_at_ms,
                expires_at_ms: loader.expires_at_ms,
                fuel_remaining_seconds: loader.fuel_remaining_seconds,
                offline_since_ms: loader.offline_since_ms,
            })
            .collect()
    }

    /// Looks up one loader view.
    pub fn inspect(&self, world: &str, x: i32, z: i32) -> Result<ChunkLoaderView, String> {
        let key = LoaderKey::new(world, x, z)?;
        let state = self.lock();
        let loader = state
            .loaders
            .get(&key)
            .ok_or_else(|| format!("no loader at {key}"))?;
        Ok(ChunkLoaderView {
            world: key.world.clone(),
            x: key.x,
            z: key.z,
            label: loader.label.clone(),
            frozen: loader.frozen || state.frozen_all,
            active: state.active.contains_key(&key),
            owner: loader.owner,
            owner_name: loader.owner_name.clone(),
            created_at_ms: loader.created_at_ms,
            expires_at_ms: loader.expires_at_ms,
            fuel_remaining_seconds: loader.fuel_remaining_seconds,
            offline_since_ms: loader.offline_since_ms,
        })
    }

    /// Acquires a ticket and records a new loader, rolling back on quota or host failure.
    pub fn add_loader(
        &self,
        server: &mut dyn ServerContext,
        world: &str,
        x: i32,
        z: i32,
        label: &str,
    ) -> Result<String, String> {
        self.add_loader_owned(server, world, x, z, label, None, None, None)
    }

    /// Acquires a ticket and records a loader with optional owner, duration and fuel limits.
    #[allow(clippy::too_many_arguments)]
    pub fn add_loader_owned(
        &self,
        server: &mut dyn ServerContext,
        world: &str,
        x: i32,
        z: i32,
        label: &str,
        owner: Option<(PlayerId, &str)>,
        duration_seconds: Option<u64>,
        fuel_seconds: Option<u64>,
    ) -> Result<String, String> {
        let key = LoaderKey::new(world, x, z)?;
        let label = normalize_label(label)?;
        let now = self.now();
        let (expires_at_ms, fuel_remaining_seconds) = {
            let state = self.lock();
            let config = &state.config;
            if !config.enabled {
                return Err("chunkloaders is disabled in configuration".to_owned());
            }
            if state.loaders.contains_key(&key) {
                return Err(format!("loader already exists: {key}"));
            }
            if state.loaders.len() >= config.max_loaders {
                let limit = config.max_loaders;
                drop(state);
                self.note_rollback(&format!("{key}: max_loaders quota {limit}"));
                return Err(format!("max_loaders quota {limit} reached"));
            }
            let world_cap = config.world_cap(&key.world);
            let in_world = state
                .loaders
                .keys()
                .filter(|existing| existing.world == key.world)
                .count();
            if in_world >= world_cap {
                drop(state);
                self.note_rollback(&format!("{key}: world quota {world_cap}"));
                return Err(format!(
                    "world quota {world_cap} reached for '{}'",
                    key.world
                ));
            }
            let duration = duration_seconds
                .filter(|seconds| *seconds > 0)
                .or((config.default_duration_seconds > 0)
                    .then_some(config.default_duration_seconds));
            let fuel = fuel_seconds
                .filter(|seconds| *seconds > 0)
                .or((config.default_fuel_seconds > 0).then_some(config.default_fuel_seconds));
            if let Some(duration) = duration
                && duration > config.max_duration_seconds
            {
                return Err(format!(
                    "duration {duration}s exceeds max_duration_seconds {}",
                    config.max_duration_seconds
                ));
            }
            if let Some(fuel) = fuel
                && fuel > config.max_fuel_seconds
            {
                return Err(format!(
                    "fuel {fuel}s exceeds max_fuel_seconds {}",
                    config.max_fuel_seconds
                ));
            }
            (
                duration.map(|seconds| now.saturating_add(seconds.saturating_mul(1_000))),
                fuel,
            )
        };
        let ticket_owner = self
            .owner()
            .ok_or_else(|| "chunk ticket owner is not bound".to_owned())?;
        let world_id =
            WorldId::new(&key.world).map_err(|err| format!("invalid world id: {err}"))?;
        let ticket = {
            let Some(host) = server.chunk_world_host() else {
                self.note_rollback(&format!("{key}: chunk world host unavailable"));
                return Err("chunk world host is unavailable".to_owned());
            };
            match host.add_chunk_ticket(&ticket_owner, &world_id, ChunkPos::new(key.x, key.z)) {
                Ok(ticket) => ticket,
                Err(err) => {
                    self.note_rollback(&format!("{key}: {err}"));
                    return Err(format!("failed to acquire chunk ticket: {err}"));
                }
            }
        };
        let commit = {
            let mut state = self.lock();
            let duplicate = state.loaders.contains_key(&key);
            let over_quota = state.loaders.len() >= state.config.max_loaders
                || state
                    .loaders
                    .keys()
                    .filter(|existing| existing.world == key.world)
                    .count()
                    >= state.config.world_cap(&key.world);
            if duplicate {
                Err(format!("loader already exists: {key}"))
            } else if over_quota {
                Err("loader quota reached while acquiring ticket".to_owned())
            } else {
                let (owner_id, owner_name) = match owner {
                    Some((id, name)) => (Some(id), name.trim().to_owned()),
                    None => (None, String::new()),
                };
                state.loaders.insert(
                    key.clone(),
                    Loader {
                        label,
                        frozen: false,
                        created_at_ms: now,
                        owner: owner_id,
                        owner_name,
                        expires_at_ms,
                        fuel_remaining_seconds,
                        last_fuel_tick_ms: now,
                        offline_since_ms: None,
                    },
                );
                state.active.insert(key.clone(), ticket);
                state.total_added = state.total_added.saturating_add(1);
                state.revision = state.revision.saturating_add(1);
                let label = state
                    .loaders
                    .get(&key)
                    .map(|loader| loader.label.clone())
                    .unwrap_or_default();
                record_recent(&mut state, format!("add {key} '{label}'"));
                Ok(())
            }
        };
        if let Err(err) = commit {
            if let Some(host) = server.chunk_world_host() {
                let _ = host.remove_chunk_ticket(&ticket_owner, ticket);
            }
            self.note_rollback(&format!("{key}: {err}"));
            return Err(err);
        }
        self.persist_state_async();
        Ok(format!(
            "Added chunk loader at {key} ({} active, {})",
            self.status().active_tickets,
            self.loaders()
                .iter()
                .find(|loader| loader.world == key.world && loader.x == key.x && loader.z == key.z)
                .map(|loader| loader.label.as_str())
                .unwrap_or("")
        ))
    }

    /// Adds fuel seconds to an existing loader, capped by `max_fuel_seconds`.
    pub fn refill_fuel(&self, world: &str, x: i32, z: i32, seconds: u64) -> Result<String, String> {
        if seconds == 0 {
            return Err("fuel seconds must be greater than zero".to_owned());
        }
        let key = LoaderKey::new(world, x, z)?;
        let remaining = {
            let mut state = self.lock();
            let max_fuel = state.config.max_fuel_seconds;
            let Some(loader) = state.loaders.get_mut(&key) else {
                return Err(format!("no loader at {key}"));
            };
            let current = loader.fuel_remaining_seconds.unwrap_or(0);
            let next = current.saturating_add(seconds).min(max_fuel).max(1);
            loader.fuel_remaining_seconds = Some(next);
            state.fuel_refills_total = state.fuel_refills_total.saturating_add(1);
            state.revision = state.revision.saturating_add(1);
            record_recent(&mut state, format!("fuel +{seconds}s {key} -> {next}s"));
            next
        };
        self.persist_state_async();
        Ok(format!(
            "{PLUGIN_NAME}: refilled fuel for {key} to {remaining}s"
        ))
    }

    /// Removes non-frozen loaders matching `world` (or every world) and releases tickets.
    pub fn purge(
        &self,
        server: &mut dyn ServerContext,
        world: Option<&str>,
    ) -> Result<String, String> {
        let world_filter = match world {
            Some(world) => Some(normalize_world(world)?),
            None => None,
        };
        let (releases, skipped_frozen, removed_count) = {
            let mut state = self.lock();
            let keys: Vec<LoaderKey> = state
                .loaders
                .keys()
                .filter(|key| {
                    world_filter
                        .as_ref()
                        .is_none_or(|world| key.world == *world)
                })
                .cloned()
                .collect();
            let mut releases = Vec::new();
            let mut skipped_frozen = 0usize;
            let mut removed_count = 0usize;
            for key in keys {
                let frozen = state.loaders.get(&key).is_some_and(|loader| loader.frozen);
                if state.frozen_all || frozen {
                    skipped_frozen += 1;
                    continue;
                }
                state.loaders.remove(&key);
                if let Some(ticket) = state.active.remove(&key) {
                    releases.push(ticket);
                }
                removed_count += 1;
            }
            if removed_count > 0 {
                state.total_removed = state.total_removed.saturating_add(removed_count as u64);
                state.revision = state.revision.saturating_add(1);
                record_recent(
                    &mut state,
                    format!(
                        "purge {}: removed {removed_count}, skipped {skipped_frozen} frozen",
                        world_filter.as_deref().unwrap_or("all")
                    ),
                );
            }
            (releases, skipped_frozen, removed_count)
        };
        if !releases.is_empty()
            && let Some(owner) = self.owner()
            && let Some(host) = server.chunk_world_host()
        {
            for ticket in releases {
                let _ = host.remove_chunk_ticket(&owner, ticket);
            }
        }
        if removed_count > 0 {
            self.persist_state_async();
        }
        Ok(format!(
            "{PLUGIN_NAME}: purged {removed_count} loader(s) ({} frozen skipped)",
            skipped_frozen
        ))
    }

    /// Evaluates duration, fuel and owner-offline expiry, releasing due tickets.
    pub fn expire_due(&self, server: &mut dyn ServerContext) -> Vec<String> {
        self.expire_due_at(server, self.now())
    }

    /// Deterministic expiry pass used by the tick task and tests.
    pub fn expire_due_at(&self, server: &mut dyn ServerContext, now_ms: u64) -> Vec<String> {
        let online: BTreeSet<PlayerId> = server.online_player_ids().into_iter().collect();
        let (releases, messages, changed) = {
            let mut state = self.lock();
            let config = state.config.clone();
            let keys: Vec<LoaderKey> = state.loaders.keys().cloned().collect();
            let mut releases: Vec<(LoaderKey, ChunkTicketId)> = Vec::new();
            let mut messages: Vec<String> = Vec::new();
            let mut changed = false;
            for key in keys {
                let frozen = state.loaders.get(&key).is_some_and(|loader| loader.frozen);
                let Some(mut loader) = state.loaders.remove(&key) else {
                    continue;
                };
                if state.frozen_all || frozen {
                    loader.offline_since_ms = None;
                    loader.last_fuel_tick_ms = now_ms;
                    state.loaders.insert(key, loader);
                    continue;
                }
                let mut reason: Option<&'static str> = None;
                if let Some(owner) = loader.owner {
                    let online_now = online.contains(&owner);
                    if !config.expire_when_owner_offline || online_now {
                        loader.offline_since_ms = None;
                    } else if loader.offline_since_ms.is_none() {
                        loader.offline_since_ms = Some(now_ms);
                    } else if let Some(since) = loader.offline_since_ms {
                        let grace_ms = config.owner_offline_grace_seconds.saturating_mul(1_000);
                        if now_ms.saturating_sub(since) >= grace_ms {
                            reason = Some("owner_offline");
                        }
                    }
                }
                if reason.is_none()
                    && loader
                        .expires_at_ms
                        .is_some_and(|expires| expires <= now_ms)
                {
                    reason = Some("duration");
                }
                if reason.is_none()
                    && let Some(fuel) = loader.fuel_remaining_seconds
                {
                    let elapsed_ms = now_ms.saturating_sub(loader.last_fuel_tick_ms);
                    let elapsed_seconds = elapsed_ms / 1_000;
                    if elapsed_seconds > 0 {
                        loader.last_fuel_tick_ms = loader
                            .last_fuel_tick_ms
                            .saturating_add(elapsed_seconds.saturating_mul(1_000));
                        let next = fuel.saturating_sub(elapsed_seconds);
                        loader.fuel_remaining_seconds = Some(next);
                        if next == 0 {
                            reason = Some("fuel");
                        }
                    }
                }
                let Some(reason) = reason else {
                    state.loaders.insert(key, loader);
                    continue;
                };
                let ticket = state.active.remove(&key);
                if let Some(ticket) = ticket {
                    releases.push((key.clone(), ticket));
                }
                state.total_removed = state.total_removed.saturating_add(1);
                state.expired_total = state.expired_total.saturating_add(1);
                state.revision = state.revision.saturating_add(1);
                record_recent(&mut state, format!("expire {key} ({reason})"));
                messages.push(format!("{PLUGIN_NAME}: expired loader at {key} ({reason})"));
                changed = true;
            }
            (releases, messages, changed)
        };
        if !releases.is_empty()
            && let Some(owner) = self.owner()
        {
            for (_, ticket) in &releases {
                if let Some(host) = server.chunk_world_host() {
                    let _ = host.remove_chunk_ticket(&owner, *ticket);
                }
            }
        }
        if changed {
            self.persist_state_async();
        }
        messages
    }

    /// Renders a border preview for a loader chunk.
    pub fn border_preview(world: &str, x: i32, z: i32) -> Result<String, String> {
        let key = LoaderKey::new(world, x, z)?;
        let min_x = i64::from(key.x) * 16;
        let max_x = min_x + 15;
        let min_z = i64::from(key.z) * 16;
        let max_z = min_z + 15;
        Ok(format!(
            "{PLUGIN_NAME}: border {} {} {} blocks x={min_x}..={max_x} z={min_z}..={max_z} center=({}.5, {}.5)",
            key.world,
            key.x,
            key.z,
            i64::from(key.x) * 16 + 8,
            i64::from(key.z) * 16 + 8
        ))
    }

    /// Removes a loader and releases its ticket unless frozen.
    pub fn remove_loader(
        &self,
        server: &mut dyn ServerContext,
        world: &str,
        x: i32,
        z: i32,
    ) -> Result<String, String> {
        let key = LoaderKey::new(world, x, z)?;
        let ticket = {
            let state = self.lock();
            let Some(loader) = state.loaders.get(&key) else {
                return Err(format!("no loader at {key}"));
            };
            if state.frozen_all || loader.frozen {
                return Err(format!(
                    "loader {key} is frozen; run /cl unfreeze {} {} {} or /cl unfreeze all first",
                    key.world, key.x, key.z
                ));
            }
            state.active.get(&key).copied()
        };
        if let Some(ticket) = ticket {
            let owner = self
                .owner()
                .ok_or_else(|| "chunk ticket owner is not bound".to_owned())?;
            let Some(host) = server.chunk_world_host() else {
                return Err("chunk world host is unavailable".to_owned());
            };
            host.remove_chunk_ticket(&owner, ticket)
                .map_err(|err| format!("failed to release chunk ticket: {err}"))?;
        }
        {
            let mut state = self.lock();
            state.loaders.remove(&key);
            state.active.remove(&key);
            state.total_removed = state.total_removed.saturating_add(1);
            state.revision = state.revision.saturating_add(1);
            record_recent(&mut state, format!("remove {key}"));
        }
        self.persist_state_async();
        Ok(format!("Removed chunk loader at {key}"))
    }

    /// Freezes or unfreezes one loader.
    pub fn set_loader_frozen(
        &self,
        world: &str,
        x: i32,
        z: i32,
        frozen: bool,
    ) -> Result<String, String> {
        let key = LoaderKey::new(world, x, z)?;
        let changed = {
            let mut state = self.lock();
            let Some(loader) = state.loaders.get_mut(&key) else {
                return Err(format!("no loader at {key}"));
            };
            if loader.frozen == frozen {
                false
            } else {
                loader.frozen = frozen;
                state.revision = state.revision.saturating_add(1);
                let action = if frozen { "freeze" } else { "unfreeze" };
                record_recent(&mut state, format!("{action} {key}"));
                true
            }
        };
        if changed {
            self.persist_state_async();
        }
        let action = if frozen { "froze" } else { "unfroze" };
        Ok(format!("{PLUGIN_NAME}: {action} {key}"))
    }

    /// Freezes or unfreezes every loader globally.
    pub fn set_all_frozen(&self, frozen: bool) -> String {
        {
            let mut state = self.lock();
            state.frozen_all = frozen;
            state.revision = state.revision.saturating_add(1);
            let action = if frozen { "freeze all" } else { "unfreeze all" };
            record_recent(&mut state, action.to_owned());
        }
        self.persist_state_async();
        format!(
            "{PLUGIN_NAME}: {} all loaders",
            if frozen { "frozen" } else { "unfrozen" }
        )
    }

    /// Resynchronizes persisted loaders for a world, rolling back the whole batch on failure.
    pub fn resync_world(
        &self,
        server: &mut dyn ServerContext,
        world_name: &str,
    ) -> Result<usize, String> {
        let world = normalize_world(world_name)?;
        let owner = self
            .owner()
            .ok_or_else(|| "chunk ticket owner is not bound".to_owned())?;
        let keys: Vec<LoaderKey> = {
            let state = self.lock();
            state
                .loaders
                .keys()
                .filter(|key| key.world == world && !state.active.contains_key(*key))
                .cloned()
                .collect()
        };
        if keys.is_empty() {
            return Ok(0);
        }
        let world_id = WorldId::new(&world).map_err(|err| format!("invalid world id: {err}"))?;
        let mut acquired: Vec<(LoaderKey, ChunkTicketId)> = Vec::new();
        {
            let Some(host) = server.chunk_world_host() else {
                self.note_rollback(&format!("resync {world}: chunk world host unavailable"));
                return Err("chunk world host is unavailable".to_owned());
            };
            for key in &keys {
                match host.add_chunk_ticket(&owner, &world_id, ChunkPos::new(key.x, key.z)) {
                    Ok(ticket) => acquired.push((key.clone(), ticket)),
                    Err(err) => {
                        let rolled = acquired.len();
                        for (_, ticket) in acquired.drain(..) {
                            let _ = host.remove_chunk_ticket(&owner, ticket);
                        }
                        self.note_rollback(&format!(
                            "resync {world}: rolled back {rolled} ticket(s): {err}"
                        ));
                        return Err(format!(
                            "WorldLoad resync for '{world}' rolled back {rolled} ticket(s): {err}"
                        ));
                    }
                }
            }
        }
        let mut committed = 0usize;
        let mut to_release: Vec<ChunkTicketId> = Vec::new();
        {
            let mut state = self.lock();
            for (key, ticket) in acquired {
                if state.loaders.contains_key(&key) && !state.active.contains_key(&key) {
                    state.active.insert(key, ticket);
                    committed += 1;
                } else {
                    to_release.push(ticket);
                }
            }
            if committed > 0 {
                state.resyncs = state.resyncs.saturating_add(1);
                state.revision = state.revision.saturating_add(1);
                record_recent(&mut state, format!("resync {world}: {committed} ticket(s)"));
            }
        }
        if !to_release.is_empty()
            && let Some(host) = server.chunk_world_host()
        {
            for ticket in to_release {
                let _ = host.remove_chunk_ticket(&owner, ticket);
            }
        }
        Ok(committed)
    }

    /// Drops stale active-ticket bookkeeping when a world unloads.
    pub fn handle_world_unload(&self, world: &str) -> usize {
        let Ok(world) = normalize_world(world) else {
            return 0;
        };
        let mut state = self.lock();
        let before = state.active.len();
        state.active.retain(|key, _| key.world != world);
        let removed = before - state.active.len();
        if removed > 0 {
            state.revision = state.revision.saturating_add(1);
            record_recent(
                &mut state,
                format!("world_unload {world}: dropped {removed} ticket(s)"),
            );
        }
        removed
    }

    /// Releases every active ticket when the plugin is disabled.
    pub fn release_all(&self, server: &mut dyn ServerContext) {
        let owner = self.owner();
        let tickets: Vec<ChunkTicketId> = {
            let mut state = self.lock();
            let tickets = state.active.values().copied().collect();
            state.active.clear();
            tickets
        };
        if let Some(owner) = owner
            && let Some(host) = server.chunk_world_host()
        {
            for ticket in tickets {
                let _ = host.remove_chunk_ticket(&owner, ticket);
            }
        }
    }

    #[must_use]
    pub fn panel_descriptor(&self) -> PanelDescriptor {
        let state = self.lock();
        let loaders: Vec<ChunkLoaderView> = state
            .loaders
            .iter()
            .map(|(key, loader)| ChunkLoaderView {
                world: key.world.clone(),
                x: key.x,
                z: key.z,
                label: loader.label.clone(),
                frozen: loader.frozen || state.frozen_all,
                active: state.active.contains_key(key),
                owner: loader.owner,
                owner_name: loader.owner_name.clone(),
                created_at_ms: loader.created_at_ms,
                expires_at_ms: loader.expires_at_ms,
                fuel_remaining_seconds: loader.fuel_remaining_seconds,
                offline_since_ms: loader.offline_since_ms,
            })
            .collect();
        let rows = loaders
            .iter()
            .map(|loader| {
                vec![
                    loader.world.clone(),
                    loader.x.to_string(),
                    loader.z.to_string(),
                    loader.label.clone(),
                    loader.frozen.to_string(),
                    loader.active.to_string(),
                    loader.owner_name.clone(),
                    loader
                        .fuel_remaining_seconds
                        .map_or_else(|| "-".to_owned(), |fuel| fuel.to_string()),
                ]
            })
            .collect();
        PanelDescriptor::new(PANEL_ID, Component::text("Sunrise ChunkLoaders"))
            .with_revision(state.revision)
            .with_widget(PanelWidget::metric("loaders", state.loaders.len() as f64))
            .with_widget(PanelWidget::metric(
                "active_tickets",
                state.active.len() as f64,
            ))
            .with_widget(PanelWidget::metric(
                "frozen_loaders",
                loaders.iter().filter(|loader| loader.frozen).count() as f64,
            ))
            .with_widget(PanelWidget::metric(
                "max_loaders",
                state.config.max_loaders as f64,
            ))
            .with_widget(PanelWidget::metric("resyncs", state.resyncs as f64))
            .with_widget(PanelWidget::metric("rollbacks", state.rollbacks as f64))
            .with_widget(PanelWidget::metric("expired_total", state.expired_total as f64))
            .with_widget(PanelWidget::new(Component::text(format!(
                "enabled={} auto_resync={} frozen_all={} max_per_world={} added={} removed={} expired={} fuel_refills={}",
                state.config.enabled,
                state.config.auto_resync,
                state.frozen_all,
                state.config.max_per_world,
                state.total_added,
                state.total_removed,
                state.expired_total,
                state.fuel_refills_total
            ))))
            .with_widget(PanelWidget::Table {
                columns: vec![
                    "world".to_owned(),
                    "x".to_owned(),
                    "z".to_owned(),
                    "label".to_owned(),
                    "frozen".to_owned(),
                    "active".to_owned(),
                    "owner".to_owned(),
                    "fuel".to_owned(),
                ],
                rows,
            })
            .with_widget(PanelWidget::log(state.recent.clone()))
            .with_evidence(EvidenceRef::new("state", STATE_FILE).with_label("Persisted loaders"))
    }
}

fn write_state(dir: &Path, state: &StoredState) -> Result<(), String> {
    let path = confined_write_path(dir, Path::new(STATE_FILE))
        .map_err(|err| format!("resolve {STATE_FILE}: {err}"))?;
    let json =
        serde_json::to_vec_pretty(state).map_err(|err| format!("serialize {STATE_FILE}: {err}"))?;
    atomic_write(&path, &json).map_err(|err| format!("write {}: {err}", path.display()))
}

#[must_use]
pub fn plugin_meta() -> PluginMeta {
    PluginMeta::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION")).with_api_version(ApiVersion::new(8, 0))
}

pub struct ChunkLoadersPlugin {
    meta: PluginMeta,
    service: Arc<ChunkLoadersService>,
    tick_task: Option<FoliaTaskId>,
}

impl ChunkLoadersPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self {
            meta: plugin_meta(),
            service: Arc::new(ChunkLoadersService::new()),
            tick_task: None,
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<ChunkLoadersService> {
        Arc::clone(&self.service)
    }

    pub(crate) fn set_tick_task(&mut self, task_id: Option<FoliaTaskId>) {
        self.tick_task = task_id;
    }

    pub(crate) fn take_tick_task(&mut self) -> Option<FoliaTaskId> {
        self.tick_task.take()
    }
}

impl Default for ChunkLoadersPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for ChunkLoadersPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let load_result = {
            let store = ctx.config();
            let loaded = load_config(&store);
            let config = match &loaded {
                Ok(config) => config.clone(),
                Err(_) => ChunkLoadersConfig::default().normalized(),
            };
            if !store.exists(CONFIG_PATH)
                && let Err(err) = save_config(&store, &config)
            {
                Err(err)
            } else {
                loaded
            }
        };
        let config = match load_result {
            Ok(config) => config,
            Err(err) => {
                ctx.logger().warn(
                    PLUGIN_NAME,
                    &format!("failed to load config, using defaults: {err}"),
                );
                ChunkLoadersConfig::default().normalized()
            }
        };
        self.service.replace_config(config);
        self.service.set_data_dir(ctx.data_dir());
        if let Err(err) = self.service.load_state() {
            ctx.logger().warn(
                PLUGIN_NAME,
                &format!("failed to load persisted loaders: {err}"),
            );
        }
        self.service.set_host_binding(ctx.chunk_ticket_owner());
        ctx.register_service(Arc::clone(&self.service))?;
        let _ = placeholders::install_papi_expansion(ctx.server(), Arc::clone(&self.service));

        let load_service = Arc::clone(&self.service);
        ctx.subscribe::<WorldLoadEvent>(EventPriority::Normal, move |event, server| {
            if !load_service.config().auto_resync {
                return;
            }
            if let Err(err) = load_service.resync_world(server, event.world.as_str()) {
                server.logger().warn(PLUGIN_NAME, &err);
            }
        });
        let unload_service = Arc::clone(&self.service);
        ctx.subscribe::<WorldUnloadEvent>(EventPriority::Normal, move |event, _server| {
            unload_service.handle_world_unload(event.world.as_str());
        });
        register_commands(ctx, Arc::clone(&self.service))?;

        let owner = ctx.folia_owner();
        let tick_service = Arc::clone(&self.service);
        let mut ticks = 0_u64;
        let task_id = ctx.server().global_scheduler_mut().run_at_fixed_rate(
            &owner,
            TICK_INTERVAL_TICKS,
            TICK_INTERVAL_TICKS,
            Box::new(move |server, _handle| {
                if ticks.is_multiple_of(TICK_INTERVAL_TICKS) {
                    let _ = placeholders::install_papi_expansion(server, Arc::clone(&tick_service));
                }
                ticks = ticks.wrapping_add(1);
                let messages = tick_service.expire_due(server);
                for message in messages {
                    server.logger().info(PLUGIN_NAME, &message);
                }
            }),
        )?;
        self.set_tick_task(Some(task_id));

        let worlds = ctx.server().world_ids();
        for world in worlds {
            let result = self.service.resync_world(ctx.server(), world.as_str());
            if let Err(err) = result {
                ctx.logger().warn(PLUGIN_NAME, &err);
            }
        }
        ctx.logger().info(PLUGIN_NAME, "enabled");
        Ok(())
    }

    fn on_disable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        if let Some(task_id) = self.take_tick_task() {
            let owner = ctx.folia_owner();
            let _ = ctx.server().global_scheduler_mut().cancel(&owner, task_id);
        }
        let _ = placeholders::unregister_papi_expansion(ctx.server());
        let service = Arc::clone(&self.service);
        service.release_all(ctx.server());
        service.clear_host_binding();
        let persist_result = {
            let store = ctx.config();
            service.persist(&store)
        };
        if let Err(err) = persist_result {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to persist config: {err}"));
        }
        if let Err(err) = service.persist_state() {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to persist state: {err}"));
        }
        ctx.logger().info(PLUGIN_NAME, "disabled");
        Ok(())
    }
}

fn register_commands(
    ctx: &mut PluginContext<'_>,
    service: Arc<ChunkLoadersService>,
) -> SdkResult<()> {
    ctx.register_command(
        CommandSpec::new(COMMAND_NAME)
            .alias(COMMAND_ALIAS)
            .permission(ADMIN_PERMISSION)
            .description("Manage persisted forced chunk loaders")
            .usage("/cl <status|list|top|inspect|border|tp|add|remove|fuel|purge|freeze|unfreeze|reload>")
            .arg(ArgSpec::optional("arguments").with_type(ArgumentType::GreedyString)),
        Box::new(move |command_ctx: &CommandContext<'_>, server, sink| {
            handle_command(&service, command_ctx, server, sink)
        }),
    )
}

fn status_lines(status: &ServiceStatus) -> Vec<String> {
    vec![
        format!(
            "{PLUGIN_NAME}: loaders={} active_tickets={} frozen_loaders={} frozen_all={}",
            status.loaders, status.active_tickets, status.frozen_loaders, status.frozen_all
        ),
        format!(
            "{PLUGIN_NAME}: quota max_loaders={} max_per_world={} enabled={} auto_resync={}",
            status.config.max_loaders,
            status.config.max_per_world,
            status.config.enabled,
            status.config.auto_resync
        ),
        format!(
            "{PLUGIN_NAME}: resyncs={} rollbacks={} added={} removed={} expired={} fuel_refills={}",
            status.resyncs,
            status.rollbacks,
            status.total_added,
            status.total_removed,
            status.expired_total,
            status.fuel_refills_total
        ),
        format!(
            "{PLUGIN_NAME}: lifecycle expire_offline={} offline_grace={}s max_duration={}s max_fuel={}s",
            status.config.expire_when_owner_offline,
            status.config.owner_offline_grace_seconds,
            status.config.max_duration_seconds,
            status.config.max_fuel_seconds
        ),
    ]
}

fn parse_loader_args<'a>(tokens: &[&'a str], offset: usize) -> Result<(&'a str, i32, i32), String> {
    let Some(world) = tokens.get(offset) else {
        return Err("missing <world>".to_owned());
    };
    let Some(x) = tokens.get(offset + 1) else {
        return Err("missing <x>".to_owned());
    };
    let Some(z) = tokens.get(offset + 2) else {
        return Err("missing <z>".to_owned());
    };
    let x = x
        .parse::<i32>()
        .map_err(|_| format!("invalid chunk x '{x}'"))?;
    let z = z
        .parse::<i32>()
        .map_err(|_| format!("invalid chunk z '{z}'"))?;
    Ok((*world, x, z))
}

fn resolve_target_player(
    server: &dyn ServerContext,
    ctx: &CommandContext<'_>,
    tokens: &[&str],
    index: usize,
) -> Result<PlayerId, String> {
    if let Some(name) = tokens.get(index) {
        server
            .player_by_name(name)
            .ok_or_else(|| format!("player '{name}' is not online"))
    } else {
        ctx.actor
            .player_id()
            .ok_or_else(|| "console must specify <player>".to_owned())
    }
}

fn describe_loader(loader: &ChunkLoaderView) -> String {
    let owner = if loader.owner_name.is_empty() {
        "-".to_owned()
    } else {
        format!(
            "{} ({})",
            loader.owner_name,
            loader
                .owner
                .map_or_else(|| "-".to_owned(), |id| id.to_string())
        )
    };
    let expires = loader
        .expires_at_ms
        .map_or_else(|| "never".to_owned(), |ms| format!("{ms}ms"));
    let fuel = loader
        .fuel_remaining_seconds
        .map_or_else(|| "unlimited".to_owned(), |seconds| format!("{seconds}s"));
    format!(
        "{PLUGIN_NAME}: {} {} {} label='{}' owner={} frozen={} active={} created={}ms expires={} fuel={} offline_since={}",
        loader.world,
        loader.x,
        loader.z,
        loader.label,
        owner,
        loader.frozen,
        loader.active,
        loader.created_at_ms,
        expires,
        fuel,
        loader
            .offline_since_ms
            .map_or_else(|| "-".to_owned(), |ms| format!("{ms}ms"))
    )
}

fn handle_command(
    service: &Arc<ChunkLoadersService>,
    ctx: &CommandContext<'_>,
    server: &mut dyn ServerContext,
    sink: &mut dyn MessageSink,
) -> CommandResult {
    let raw = ctx.args.join(" ");
    let tokens: Vec<&str> = raw.split_whitespace().collect();
    let Some((&subcommand, _)) = tokens.split_first() else {
        let message = format!(
            "{PLUGIN_NAME}: Usage: /cl <status|list|top|inspect|border|tp|add|remove|fuel|purge|freeze|unfreeze|reload>"
        );
        sink.send_message(&message);
        return CommandResult::Ok(Some(message));
    };
    match subcommand.to_ascii_lowercase().as_str() {
        "status" => {
            let lines = status_lines(&service.status());
            for line in &lines {
                sink.send_message(line);
            }
            CommandResult::Ok(Some(lines.join("\n")))
        }
        "list" | "top" => {
            let limit = if subcommand.eq_ignore_ascii_case("top") {
                tokens
                    .get(1)
                    .and_then(|raw| raw.parse::<usize>().ok())
                    .unwrap_or(10)
                    .clamp(1, 100)
            } else {
                tokens
                    .get(1)
                    .and_then(|raw| raw.parse::<usize>().ok())
                    .unwrap_or(100)
                    .clamp(1, 1000)
            };
            let world_filter = if subcommand.eq_ignore_ascii_case("list") {
                tokens
                    .get(1)
                    .filter(|raw| raw.parse::<usize>().is_err())
                    .and_then(|raw| normalize_world(raw).ok())
            } else {
                None
            };
            let mut loaders = service.loaders();
            if let Some(world) = world_filter {
                loaders.retain(|loader| loader.world == world);
            }
            loaders.truncate(limit);
            if loaders.is_empty() {
                let message = format!("{PLUGIN_NAME}: no chunk loaders configured");
                sink.send_message(&message);
                return CommandResult::Ok(Some(message));
            }
            let lines: Vec<String> = loaders
                .iter()
                .map(|loader| {
                    let fuel = loader
                        .fuel_remaining_seconds
                        .map_or_else(|| "-".to_owned(), |seconds| format!("{seconds}s"));
                    format!(
                        "{PLUGIN_NAME}: {} {} {} label='{}' owner='{}' frozen={} active={} fuel={}",
                        loader.world,
                        loader.x,
                        loader.z,
                        loader.label,
                        loader.owner_name,
                        loader.frozen,
                        loader.active,
                        fuel
                    )
                })
                .collect();
            for line in &lines {
                sink.send_message(line);
            }
            CommandResult::Ok(Some(lines.join("\n")))
        }
        "inspect" => {
            let (world, x, z) = match parse_loader_args(&tokens, 1) {
                Ok(parsed) => parsed,
                Err(err) => {
                    let message =
                        format!("{PLUGIN_NAME}: {err}. Usage: /cl inspect <world> <x> <z>");
                    sink.send_message(&message);
                    return CommandResult::Usage(message);
                }
            };
            match service.inspect(world, x, z) {
                Ok(loader) => {
                    let message = describe_loader(&loader);
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{PLUGIN_NAME}: {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "border" | "preview" => {
            let (world, x, z) = match parse_loader_args(&tokens, 1) {
                Ok(parsed) => parsed,
                Err(err) => {
                    let message =
                        format!("{PLUGIN_NAME}: {err}. Usage: /cl border <world> <x> <z> [player]");
                    sink.send_message(&message);
                    return CommandResult::Usage(message);
                }
            };
            let target = match resolve_target_player(server, ctx, &tokens, 4) {
                Ok(target) => target,
                Err(err) => {
                    let message = format!("{PLUGIN_NAME}: {err}");
                    sink.send_message(&message);
                    return CommandResult::Usage(message);
                }
            };
            let preview = match ChunkLoadersService::border_preview(world, x, z) {
                Ok(preview) => preview,
                Err(err) => {
                    let message = format!("{PLUGIN_NAME}: {err}");
                    sink.send_message(&message);
                    return CommandResult::Error(message);
                }
            };
            let component = Component::text(preview.clone());
            let _ = server.with_player(target, &mut |view| {
                view.send_component(&component);
                view.send_action_bar(&component);
            });
            sink.send_message(&preview);
            CommandResult::Ok(Some(preview))
        }
        "tp" => {
            let (world, x, z) = match parse_loader_args(&tokens, 1) {
                Ok(parsed) => parsed,
                Err(err) => {
                    let message =
                        format!("{PLUGIN_NAME}: {err}. Usage: /cl tp <world> <x> <z> [player]");
                    sink.send_message(&message);
                    return CommandResult::Usage(message);
                }
            };
            let target = match resolve_target_player(server, ctx, &tokens, 4) {
                Ok(target) => target,
                Err(err) => {
                    let message = format!("{PLUGIN_NAME}: {err}");
                    sink.send_message(&message);
                    return CommandResult::Usage(message);
                }
            };
            let key = match LoaderKey::new(world, x, z) {
                Ok(key) => key,
                Err(err) => {
                    let message = format!("{PLUGIN_NAME}: {err}");
                    sink.send_message(&message);
                    return CommandResult::Error(message);
                }
            };
            let world_id = match WorldId::new(&key.world) {
                Ok(world_id) => world_id,
                Err(err) => {
                    let message = format!("{PLUGIN_NAME}: invalid world id: {err}");
                    sink.send_message(&message);
                    return CommandResult::Error(message);
                }
            };
            let center_x = i64::from(key.x) * 16 + 8;
            let center_z = i64::from(key.z) * 16 + 8;
            let current_y = {
                let mut y = None;
                let _ = server.with_player(target, &mut |view| {
                    let location = view.location();
                    if location.world == world_id {
                        y = Some(location.y);
                    }
                });
                y.unwrap_or(64.0)
            };
            let location = Location::at(world_id, center_x as f64, current_y, center_z as f64);
            let teleported = server.with_player(target, &mut |view| {
                let _ = view.teleport(location.clone());
            });
            let message = if teleported {
                format!(
                    "{PLUGIN_NAME}: teleported {} to loader {key} center ({center_x}, {center_z})",
                    target
                )
            } else {
                format!("{PLUGIN_NAME}: player {target} is not online")
            };
            sink.send_message(&message);
            if teleported {
                CommandResult::Ok(Some(message))
            } else {
                CommandResult::Error(message)
            }
        }
        "add" => {
            let (world, x, z) = match parse_loader_args(&tokens, 1) {
                Ok(parsed) => parsed,
                Err(err) => {
                    let message = format!(
                        "{PLUGIN_NAME}: {err}. Usage: /cl add <world> <x> <z> [label] [duration=secs] [fuel=secs] [owner=player]"
                    );
                    sink.send_message(&message);
                    return CommandResult::Usage(message);
                }
            };
            let mut label_parts: Vec<&str> = Vec::new();
            let mut duration = None;
            let mut fuel = None;
            let mut owner_token: Option<&str> = None;
            for token in &tokens[4..] {
                if let Some(value) = token.strip_prefix("duration=") {
                    match value.parse::<u64>() {
                        Ok(parsed) => duration = Some(parsed),
                        Err(_) => {
                            let message = format!("{PLUGIN_NAME}: invalid duration '{value}'");
                            sink.send_message(&message);
                            return CommandResult::Usage(message);
                        }
                    }
                } else if let Some(value) = token.strip_prefix("fuel=") {
                    match value.parse::<u64>() {
                        Ok(parsed) => fuel = Some(parsed),
                        Err(_) => {
                            let message = format!("{PLUGIN_NAME}: invalid fuel '{value}'");
                            sink.send_message(&message);
                            return CommandResult::Usage(message);
                        }
                    }
                } else if let Some(value) = token.strip_prefix("owner=") {
                    owner_token = Some(value);
                } else {
                    label_parts.push(token);
                }
            }
            let label = label_parts.join(" ");
            let owner: Option<(PlayerId, String)> = if let Some(name) = owner_token {
                server
                    .player_by_name(name)
                    .map(|id| (id, name.to_owned()))
                    .or_else(|| {
                        server
                            .offline_player_by_name(name)
                            .map(|player| (player.id(), name.to_owned()))
                    })
            } else {
                ctx.actor
                    .player_ref()
                    .map(|player| (player.id, player.name.clone()))
            };
            if owner_token.is_some() && owner.is_none() {
                let message = format!(
                    "{PLUGIN_NAME}: owner '{}' was not found",
                    owner_token.unwrap_or("")
                );
                sink.send_message(&message);
                return CommandResult::Error(message);
            }
            let owner_ref = owner.as_ref().map(|(id, name)| (*id, name.as_str()));
            match service.add_loader_owned(server, world, x, z, &label, owner_ref, duration, fuel) {
                Ok(message) => {
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{PLUGIN_NAME}: {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "remove" => {
            let (world, x, z) = match parse_loader_args(&tokens, 1) {
                Ok(parsed) => parsed,
                Err(err) => {
                    let message =
                        format!("{PLUGIN_NAME}: {err}. Usage: /cl remove <world> <x> <z>");
                    sink.send_message(&message);
                    return CommandResult::Usage(message);
                }
            };
            match service.remove_loader(server, world, x, z) {
                Ok(message) => {
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{PLUGIN_NAME}: {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "fuel" => {
            let (world, x, z) = match parse_loader_args(&tokens, 1) {
                Ok(parsed) => parsed,
                Err(err) => {
                    let message =
                        format!("{PLUGIN_NAME}: {err}. Usage: /cl fuel <world> <x> <z> <seconds>");
                    sink.send_message(&message);
                    return CommandResult::Usage(message);
                }
            };
            let seconds = match tokens.get(4).and_then(|raw| raw.parse::<u64>().ok()) {
                Some(seconds) => seconds,
                None => {
                    let message = format!(
                        "{PLUGIN_NAME}: invalid or missing seconds. Usage: /cl fuel <world> <x> <z> <seconds>"
                    );
                    sink.send_message(&message);
                    return CommandResult::Usage(message);
                }
            };
            match service.refill_fuel(world, x, z, seconds) {
                Ok(message) => {
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{PLUGIN_NAME}: {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "purge" => {
            let world = tokens
                .get(1)
                .filter(|arg| !arg.eq_ignore_ascii_case("all"))
                .copied();
            match service.purge(server, world) {
                Ok(message) => {
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{PLUGIN_NAME}: {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "freeze" | "unfreeze" => {
            let frozen = subcommand.eq_ignore_ascii_case("freeze");
            let message = if tokens
                .get(1)
                .is_some_and(|arg| arg.eq_ignore_ascii_case("all"))
            {
                service.set_all_frozen(frozen)
            } else {
                let (world, x, z) = match parse_loader_args(&tokens, 1) {
                    Ok(parsed) => parsed,
                    Err(err) => {
                        let message = format!(
                            "{PLUGIN_NAME}: {err}. Usage: /cl {subcommand} <world> <x> <z> | all"
                        );
                        sink.send_message(&message);
                        return CommandResult::Usage(message);
                    }
                };
                match service.set_loader_frozen(world, x, z, frozen) {
                    Ok(message) => message,
                    Err(err) => {
                        let message = format!("{PLUGIN_NAME}: {err}");
                        sink.send_message(&message);
                        return CommandResult::Error(message);
                    }
                }
            };
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "reload" => {
            let store = ScopedConfigStore::new(server.config(), PLUGIN_NAME);
            match service.reload(&store) {
                Ok(config) => {
                    let message = format!(
                        "{PLUGIN_NAME}: reloaded {CONFIG_PATH} (max_loaders={}, max_per_world={}, auto_resync={}, offline_expiry={})",
                        config.max_loaders,
                        config.max_per_world,
                        config.auto_resync,
                        config.expire_when_owner_offline
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{PLUGIN_NAME}: reload failed: {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "help" => {
            let message = format!(
                "{PLUGIN_NAME}: /cl status | list [world] | top [limit] | inspect <world> <x> <z> | border <world> <x> <z> [player] | tp <world> <x> <z> [player] | add <world> <x> <z> [label] [duration=secs] [fuel=secs] [owner=player] | remove <world> <x> <z> | fuel <world> <x> <z> <seconds> | purge [world] | freeze <world> <x> <z>|all | unfreeze <world> <x> <z>|all | reload"
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        other => {
            let message = format!(
                "{PLUGIN_NAME}: unknown subcommand '{other}'. Usage: /cl <status|list|top|inspect|border|tp|add|remove|fuel|purge|freeze|unfreeze|reload>"
            );
            sink.send_message(&message);
            CommandResult::Usage(message)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use sunrise_plugin_sdk::live_host::LiveServerHost;
    use sunrise_plugin_sdk::world::MockWorld;

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sunrise-chunkloaders-{tag}-{}-{}",
            std::process::id(),
            current_millis()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn owner() -> ChunkTicketOwner {
        let mut host = LiveServerHost::new();
        host.plugin_context(PLUGIN_NAME).chunk_ticket_owner()
    }

    fn host_with_world(world: &str) -> LiveServerHost {
        let mut host = LiveServerHost::new();
        host.server_mut()
            .add_world(MockWorld::new(WorldId::new(world).expect("world id")));
        host
    }

    #[test]
    fn crash_restart_restores_loaders_and_freeze_flags() {
        let dir = temp_dir("restart");
        let service = ChunkLoadersService::new();
        service.set_data_dir(dir.clone());
        service.replace_config(ChunkLoadersConfig::default());
        service.set_host_binding(owner());
        let mut host = host_with_world("overworld");
        service
            .add_loader(&mut host, "overworld", 4, -2, "spawn")
            .expect("add loader");
        service
            .set_loader_frozen("overworld", 4, -2, true)
            .expect("freeze loader");
        service.persist_state().expect("persist state");

        let restarted = ChunkLoadersService::new();
        restarted.set_data_dir(dir.clone());
        assert!(restarted.load_state().expect("load state"));
        let loaders = restarted.loaders();
        assert_eq!(loaders.len(), 1);
        assert_eq!(loaders[0].world, "overworld");
        assert_eq!((loaders[0].x, loaders[0].z), (4, -2));
        assert_eq!(loaders[0].label, "spawn");
        assert!(loaders[0].frozen);
        assert!(!loaders[0].active);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn quota_rejection_and_failed_ticket_leave_no_partial_loader() {
        let dir = temp_dir("quota");
        let service = ChunkLoadersService::new();
        service.set_data_dir(dir.clone());
        service.replace_config(ChunkLoadersConfig {
            max_loaders: 1,
            max_per_world: 1,
            ..ChunkLoadersConfig::default()
        });
        service.set_host_binding(owner());
        let mut host = host_with_world("overworld");
        service
            .add_loader(&mut host, "overworld", 0, 0, "first")
            .expect("first loader");
        assert!(
            service
                .add_loader(&mut host, "overworld", 1, 0, "second")
                .is_err()
        );
        assert_eq!(service.status().loaders, 1);
        assert_eq!(service.status().active_tickets, 1);
        assert_eq!(service.status().rollbacks, 1);

        let mut empty = LiveServerHost::new();
        service.replace_config(ChunkLoadersConfig {
            max_loaders: 4,
            max_per_world: 4,
            ..ChunkLoadersConfig::default()
        });
        assert!(
            service
                .add_loader(&mut empty, "missing", 0, 0, "x")
                .is_err()
        );
        assert_eq!(service.status().loaders, 1);
        assert_eq!(service.status().rollbacks, 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn world_load_resync_and_freeze_protect_tickets() {
        let dir = temp_dir("resync");
        let service = ChunkLoadersService::new();
        service.set_data_dir(dir.clone());
        service.set_host_binding(owner());
        let mut host = host_with_world("overworld");
        service
            .add_loader(&mut host, "overworld", 2, 3, "portal")
            .expect("loader");
        service.set_all_frozen(true);
        assert!(service.remove_loader(&mut host, "overworld", 2, 3).is_err());
        service.set_all_frozen(false);
        assert!(service.remove_loader(&mut host, "overworld", 2, 3).is_ok());
        assert_eq!(service.status().loaders, 0);

        // Persisted loaders restored without active tickets resync on world load.
        let dir2 = temp_dir("resync2");
        let first = ChunkLoadersService::new();
        first.set_data_dir(dir2.clone());
        let owner = owner();
        first.set_host_binding(owner.clone());
        let mut host = host_with_world("overworld");
        first
            .add_loader(&mut host, "overworld", 1, 1, "base")
            .expect("loader");
        first.persist_state().expect("persist");
        assert_eq!(first.handle_world_unload("overworld"), 1);

        let restarted = ChunkLoadersService::new();
        restarted.set_data_dir(dir2.clone());
        assert!(restarted.load_state().expect("load"));
        restarted.set_host_binding(owner);
        let mut host = host_with_world("overworld");
        assert_eq!(restarted.resync_world(&mut host, "overworld").unwrap(), 1);
        assert_eq!(restarted.status().active_tickets, 1);
        assert_eq!(restarted.status().resyncs, 1);
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(dir2);
    }

    #[test]
    fn state_paths_reject_traversal_and_symlinks() {
        let dir = temp_dir("confined");
        std::fs::create_dir_all(dir.join("real")).expect("real");
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).expect("symlink");
        assert!(confined_write_path(&dir, Path::new("../escape.json")).is_err());
        #[cfg(unix)]
        assert!(confined_write_path(&dir, Path::new("link/state.json")).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
    fn manual_clock(start: u64) -> (Arc<AtomicU64>, Arc<dyn Fn() -> u64 + Send + Sync>) {
        let now = Arc::new(AtomicU64::new(start));
        let handle = Arc::clone(&now);
        let clock: Arc<dyn Fn() -> u64 + Send + Sync> =
            Arc::new(move || handle.load(Ordering::SeqCst));
        (now, clock)
    }

    fn host_with_player(world: &str, id: PlayerId, name: &str) -> LiveServerHost {
        use sunrise_plugin_sdk::player::MockPlayer;
        use sunrise_plugin_sdk::spatial::Location;
        let mut host = host_with_world(world);
        host.server_mut().add_player(MockPlayer::new(
            id,
            name,
            Location::at(WorldId::new(world).expect("world"), 0.0, 64.0, 0.0),
        ));
        host
    }

    #[test]
    fn duration_and_fuel_expire_and_fuel_refill_extends() {
        let dir = temp_dir("limits");
        let (now, clock) = manual_clock(1_000_000);
        let service = ChunkLoadersService::with_clock(clock);
        service.set_data_dir(dir.clone());
        service.set_host_binding(owner());
        let mut host = host_with_world("overworld");
        service
            .add_loader_owned(
                &mut host,
                "overworld",
                0,
                0,
                "timed",
                None,
                Some(10),
                Some(3),
            )
            .expect("timed loader");
        let view = service.inspect("overworld", 0, 0).expect("inspect");
        assert_eq!(view.fuel_remaining_seconds, Some(3));
        assert_eq!(view.expires_at_ms, Some(1_010_000));

        now.store(1_002_000, Ordering::SeqCst);
        assert!(service.expire_due(&mut host).is_empty());
        assert_eq!(
            service
                .inspect("overworld", 0, 0)
                .expect("still present")
                .fuel_remaining_seconds,
            Some(1)
        );
        service.refill_fuel("overworld", 0, 0, 5).expect("refill");
        assert_eq!(
            service
                .inspect("overworld", 0, 0)
                .expect("still present")
                .fuel_remaining_seconds,
            Some(6)
        );

        now.store(1_008_000, Ordering::SeqCst);
        let expired = service.expire_due(&mut host);
        assert!(expired.iter().any(|line| line.contains("(fuel)")));
        assert_eq!(service.status().loaders, 0);
        assert_eq!(service.status().expired_total, 1);

        service
            .add_loader_owned(
                &mut host,
                "overworld",
                1,
                0,
                "duration",
                None,
                Some(5),
                None,
            )
            .expect("duration loader");
        now.store(1_013_500, Ordering::SeqCst);
        let expired = service.expire_due(&mut host);
        assert!(expired.iter().any(|line| line.contains("(duration)")));
        assert_eq!(service.status().loaders, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn owner_offline_expiry_respects_grace_and_online_owner() {
        let dir = temp_dir("offline");
        let (now, clock) = manual_clock(10_000);
        let service = ChunkLoadersService::with_clock(clock);
        service.set_data_dir(dir.clone());
        service.set_host_binding(owner());
        service.replace_config(ChunkLoadersConfig {
            owner_offline_grace_seconds: 2,
            ..ChunkLoadersConfig::default()
        });
        let player = PlayerId::new(42);
        let mut host = host_with_world("overworld");
        service
            .add_loader_owned(
                &mut host,
                "overworld",
                0,
                0,
                "owned",
                Some((player, "Alex")),
                None,
                None,
            )
            .expect("loader");

        // Owner offline: first pass starts grace, second pass within grace keeps loader.
        assert!(service.expire_due(&mut host).is_empty());
        now.store(11_500, Ordering::SeqCst);
        assert!(service.expire_due(&mut host).is_empty());
        assert_eq!(service.status().loaders, 1);

        // Online owner resets offline timer.
        let mut online_host = host_with_player("overworld", player, "Alex");
        service.set_data_dir(dir.clone());
        now.store(12_000, Ordering::SeqCst);
        assert!(service.expire_due(&mut online_host).is_empty());
        assert!(
            service
                .inspect("overworld", 0, 0)
                .expect("loader")
                .offline_since_ms
                .is_none()
        );

        // Going offline again past grace expires the loader.
        now.store(12_000, Ordering::SeqCst);
        assert!(service.expire_due(&mut host).is_empty());
        now.store(14_500, Ordering::SeqCst);
        let expired = service.expire_due(&mut host);
        assert!(expired.iter().any(|line| line.contains("(owner_offline)")));
        assert_eq!(service.status().loaders, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn per_world_caps_purge_inspect_and_border_helpers() {
        let dir = temp_dir("caps-purge");
        let service = ChunkLoadersService::new();
        service.set_data_dir(dir.clone());
        service.set_host_binding(owner());
        let mut caps = BTreeMap::new();
        caps.insert("overworld".to_owned(), 2);
        service.replace_config(ChunkLoadersConfig {
            max_loaders: 4,
            max_per_world: 1,
            per_world_caps: caps,
            ..ChunkLoadersConfig::default()
        });
        let mut host = host_with_world("overworld");
        host.server_mut()
            .add_world(MockWorld::new(WorldId::new("nether").expect("world")));
        service
            .add_loader(&mut host, "overworld", 0, 0, "a")
            .expect("a");
        service
            .add_loader(&mut host, "overworld", 1, 0, "b")
            .expect("b");
        assert!(
            service
                .add_loader(&mut host, "overworld", 2, 0, "c")
                .is_err()
        );
        service
            .add_loader(&mut host, "nether", 0, 0, "n")
            .expect("n");
        assert!(service.add_loader(&mut host, "nether", 1, 0, "n2").is_err());

        service
            .set_loader_frozen("overworld", 0, 0, true)
            .expect("freeze");
        let message = service.purge(&mut host, None).expect("purge");
        assert!(message.contains("purged 2 loader(s)"));
        assert!(message.contains("1 frozen skipped"));
        assert_eq!(service.status().loaders, 1);
        assert_eq!(service.status().active_tickets, 1);
        assert_eq!(service.status().total_removed, 2);

        let preview = ChunkLoadersService::border_preview("overworld", 1, -1).expect("border");
        assert!(preview.contains("x=16..=31"));
        assert!(preview.contains("center=(24.5, -8.5)"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn admin_commands_inspect_border_tp_and_purge() {
        use sunrise_plugin_sdk::actor::{CommandActor, VecMessageSink};
        use sunrise_plugin_sdk::manager::PluginManager;
        use sunrise_plugin_sdk::player::{MockPlayer, Player};
        use sunrise_plugin_sdk::spatial::Location;

        let player = PlayerId::new(9);
        let mut host = host_with_world("overworld");
        host.server_mut().add_player(MockPlayer::new(
            player,
            "Alex",
            Location::at(WorldId::new("overworld").expect("world"), 0.0, 70.0, 0.0),
        ));
        let mut manager = PluginManager::new();
        manager
            .register(Box::new(ChunkLoadersPlugin::new()))
            .expect("register");
        manager
            .enable_plugin(PLUGIN_NAME, &mut host)
            .expect("enable");

        let run =
            |host: &mut LiveServerHost, line: &str| -> (SdkResult<CommandResult>, Vec<String>) {
                let actor = CommandActor::console();
                let mut sink = VecMessageSink::new();
                let dispatcher = std::mem::take(host.commands_mut());
                let result = dispatcher.dispatch(&actor, host, line, &mut sink);
                *host.commands_mut() = dispatcher;
                (result, sink.messages().to_vec())
            };

        let (result, messages) = run(
            &mut host,
            "cl add overworld 2 3 spawn duration=3600 fuel=30",
        );
        assert!(result.is_ok());
        assert!(messages.iter().any(|m| m.contains("Added chunk loader")));

        let (_, messages) = run(&mut host, "cl inspect overworld 2 3");
        assert!(
            messages
                .iter()
                .any(|m| m.contains("label='spawn'") && m.contains("fuel=30s"))
        );

        let (_, messages) = run(&mut host, "cl border overworld 2 3 Alex");
        assert!(messages.iter().any(|m| m.contains("x=32..=47")));

        let (_, messages) = run(&mut host, "cl tp overworld 2 3 Alex");
        assert!(messages.iter().any(|m| m.contains("teleported")));
        let location = host
            .server()
            .mock_player(player)
            .expect("player")
            .location();
        assert_eq!(location.x, 40.0);
        assert_eq!(location.z, 56.0);
        assert_eq!(location.y, 70.0);

        let (_, messages) = run(&mut host, "cl purge");
        assert!(messages.iter().any(|m| m.contains("purged 1 loader(s)")));
        manager
            .disable_plugin(PLUGIN_NAME, &mut host)
            .expect("disable");
    }
}
