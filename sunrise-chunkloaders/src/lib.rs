#![forbid(unsafe_code)]
//! `sunrise-chunkloaders`: persistent forced chunk tickets with WorldLoad resync,
//! quota rollback, freeze/unfreeze and `/cl` administration.

use std::collections::BTreeMap;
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
use sunrise_plugin_sdk::identity::WorldId;
use sunrise_plugin_sdk::manager::{Plugin, PluginContext};
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{SdkResult, ServerContext};
use sunrise_plugin_sdk::spatial::ChunkPos;

use crate::config::{CONFIG_PATH, ChunkLoadersConfig, load_config, save_config};
use crate::storage::{atomic_write, confined_read_path, confined_write_path};

pub mod config;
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
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ChunkLoaderView {
    pub world: String,
    pub x: i32,
    pub z: i32,
    pub label: String,
    pub frozen: bool,
    pub active: bool,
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
                recent: Vec::new(),
            }),
            owner: Mutex::new(None),
            data_dir: Mutex::new(None),
            write_lock: Arc::new(Mutex::new(())),
            last_written_revision: Arc::new(Mutex::new(0)),
        }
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
            })
            .collect()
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
        let key = LoaderKey::new(world, x, z)?;
        let label = normalize_label(label)?;
        {
            let state = self.lock();
            if !state.config.enabled {
                return Err("chunkloaders is disabled in configuration".to_owned());
            }
            if state.loaders.contains_key(&key) {
                return Err(format!("loader already exists: {key}"));
            }
            if state.loaders.len() >= state.config.max_loaders {
                let limit = state.config.max_loaders;
                drop(state);
                self.note_rollback(&format!("{key}: max_loaders quota {limit}"));
                return Err(format!("max_loaders quota {limit} reached"));
            }
            let in_world = state
                .loaders
                .keys()
                .filter(|existing| existing.world == key.world)
                .count();
            if in_world >= state.config.max_per_world {
                let limit = state.config.max_per_world;
                drop(state);
                self.note_rollback(&format!("{key}: max_per_world quota {limit}"));
                return Err(format!(
                    "max_per_world quota {limit} reached for '{}'",
                    key.world
                ));
            }
        }
        let owner = self
            .owner()
            .ok_or_else(|| "chunk ticket owner is not bound".to_owned())?;
        let world_id =
            WorldId::new(&key.world).map_err(|err| format!("invalid world id: {err}"))?;
        let ticket = {
            let Some(host) = server.chunk_world_host() else {
                self.note_rollback(&format!("{key}: chunk world host unavailable"));
                return Err("chunk world host is unavailable".to_owned());
            };
            match host.add_chunk_ticket(&owner, &world_id, ChunkPos::new(key.x, key.z)) {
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
                    >= state.config.max_per_world;
            if duplicate {
                Err(format!("loader already exists: {key}"))
            } else if over_quota {
                Err("loader quota reached while acquiring ticket".to_owned())
            } else {
                state.loaders.insert(
                    key.clone(),
                    Loader {
                        label,
                        frozen: false,
                        created_at_ms: current_millis(),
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
                let _ = host.remove_chunk_ticket(&owner, ticket);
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
            .with_widget(PanelWidget::new(Component::text(format!(
                "enabled={} auto_resync={} frozen_all={} max_per_world={} added={} removed={}",
                state.config.enabled,
                state.config.auto_resync,
                state.frozen_all,
                state.config.max_per_world,
                state.total_added,
                state.total_removed
            ))))
            .with_widget(PanelWidget::Table {
                columns: vec![
                    "world".to_owned(),
                    "x".to_owned(),
                    "z".to_owned(),
                    "label".to_owned(),
                    "frozen".to_owned(),
                    "active".to_owned(),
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
}

impl ChunkLoadersPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self {
            meta: plugin_meta(),
            service: Arc::new(ChunkLoadersService::new()),
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<ChunkLoadersService> {
        Arc::clone(&self.service)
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
            .usage("/cl <status|list|top|add|remove|freeze|unfreeze|reload>")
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
            "{PLUGIN_NAME}: resyncs={} rollbacks={} added={} removed={}",
            status.resyncs, status.rollbacks, status.total_added, status.total_removed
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
            "{PLUGIN_NAME}: Usage: /cl <status|list|top|add|remove|freeze|unfreeze|reload>"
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
                    format!(
                        "{PLUGIN_NAME}: {} {} {} label='{}' frozen={} active={}",
                        loader.world,
                        loader.x,
                        loader.z,
                        loader.label,
                        loader.frozen,
                        loader.active
                    )
                })
                .collect();
            for line in &lines {
                sink.send_message(line);
            }
            CommandResult::Ok(Some(lines.join("\n")))
        }
        "add" => {
            let (world, x, z) = match parse_loader_args(&tokens, 1) {
                Ok(parsed) => parsed,
                Err(err) => {
                    let message =
                        format!("{PLUGIN_NAME}: {err}. Usage: /cl add <world> <x> <z> [label]");
                    sink.send_message(&message);
                    return CommandResult::Usage(message);
                }
            };
            let label = tokens[4..].join(" ");
            match service.add_loader(server, world, x, z, &label) {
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
                        "{PLUGIN_NAME}: reloaded {CONFIG_PATH} (max_loaders={}, max_per_world={}, auto_resync={})",
                        config.max_loaders, config.max_per_world, config.auto_resync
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
                "{PLUGIN_NAME}: /cl status | list [world] | top [limit] | add <world> <x> <z> [label] | remove <world> <x> <z> | freeze <world> <x> <z>|all | unfreeze <world> <x> <z>|all | reload"
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        other => {
            let message = format!(
                "{PLUGIN_NAME}: unknown subcommand '{other}'. Usage: /cl <status|list|top|add|remove|freeze|unfreeze|reload>"
            );
            sink.send_message(&message);
            CommandResult::Usage(message)
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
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
}
