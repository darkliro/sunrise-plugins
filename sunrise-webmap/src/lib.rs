#![forbid(unsafe_code)]
//! `sunrise-webmap`: per-world tile index, markers, player pins and panel export.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::brigadier::ArgumentType;
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::config::{ConfigStore, ScopedConfigStore};
use sunrise_plugin_sdk::error::{SdkError, SdkResult};
use sunrise_plugin_sdk::event::EventPriority;
use sunrise_plugin_sdk::events::block::{BlockBreakEvent, BlockPlaceEvent};
use sunrise_plugin_sdk::events::player::{PlayerJoinEvent, PlayerMoveEvent, PlayerQuitEvent};
use sunrise_plugin_sdk::identity::{PlayerId, WorldId};
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext, ServerContext};
use sunrise_plugin_sdk::spatial::BlockPos;
use sunrise_plugin_sdk::world::BlockState;

mod storage;
use crate::storage::{atomic_write, confined_read_path, confined_write_path};

pub const PLUGIN_NAME: &str = "sunrise-webmap";
pub const WEBMAP_PREFIX: &str = "[Webmap]";
pub const ADMIN_PERMISSION: &str = "sunrise.webmap.admin";
pub const EXPORT_PERMISSION: &str = "sunrise.webmap.export";
pub const CONFIG_PATH: &str = "webmap.toml";
pub const STATE_FILE: &str = "webmap-state.json";
const STATE_VERSION: u32 = 1;
pub const DEFAULT_TILE_RESOLUTION: usize = 32;
pub const MAX_TILE_RESOLUTION: usize = 64;
pub const MAX_TILE_BYTES_LIMIT: usize = 4 * 1024 * 1024;
pub const MAX_TILE_COORD: i32 = 1_000_000;
pub const TILE_CHUNKS: i32 = 16;
pub const CHUNK_BLOCKS: i32 = 16;
pub const TILE_BLOCKS: i32 = TILE_CHUNKS * CHUNK_BLOCKS;
pub const MAX_WORLDS: usize = 64;
pub const MAX_TILES_PER_WORLD: usize = 65_536;
pub const MAX_MARKERS: usize = 1_024;
pub const MAX_MARKER_NAME: usize = 32;
pub const MAX_WORLD_NAME: usize = 64;
pub const MAX_LABEL_LEN: usize = 64;
pub const MAX_DIMENSION_LEN: usize = 64;
pub const MAX_PLAYER_NAME: usize = 32;
pub const MAX_PLAYERS: usize = 4_096;
pub const MAX_COORD: f64 = 30_000_000.0;

fn current_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebmapConfig {
    pub export_enabled: bool,
    pub tile_resolution: usize,
    pub max_tile_bytes: usize,
    pub max_exports_per_minute: usize,
}

impl Default for WebmapConfig {
    fn default() -> Self {
        Self {
            export_enabled: true,
            tile_resolution: DEFAULT_TILE_RESOLUTION,
            max_tile_bytes: 262_144,
            max_exports_per_minute: 12,
        }
    }
}

impl WebmapConfig {
    #[must_use]
    pub fn normalized(mut self) -> Self {
        self.tile_resolution = self.tile_resolution.clamp(8, MAX_TILE_RESOLUTION);
        self.max_tile_bytes = self.max_tile_bytes.clamp(1_024, MAX_TILE_BYTES_LIMIT);
        self.max_exports_per_minute = self.max_exports_per_minute.clamp(1, 120);
        self
    }
}

pub fn load_config(store: &dyn ConfigStore) -> SdkResult<WebmapConfig> {
    match store.load_raw(CONFIG_PATH)? {
        Some(raw) => toml::from_str::<WebmapConfig>(&raw)
            .map(WebmapConfig::normalized)
            .map_err(|err| SdkError::ConfigError(format!("invalid {CONFIG_PATH}: {err}"))),
        None => Ok(WebmapConfig::default().normalized()),
    }
}

pub fn save_config(store: &dyn ConfigStore, config: &WebmapConfig) -> SdkResult<()> {
    let normalized = config.clone().normalized();
    let raw = toml::to_string(&normalized)
        .map_err(|err| SdkError::ConfigError(format!("failed to render {CONFIG_PATH}: {err}")))?;
    store.save_raw(CONFIG_PATH, &raw)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebmapError {
    InvalidName,
    InvalidWorld,
    InvalidDimension,
    InvalidLabel,
    InvalidCoords,
    InvalidYaw,
    InvalidKind,
    InvalidProjection,
    InvalidPlayerName,
    WorldLimitReached,
    TileLimitReached,
    MarkerLimitReached,
    PlayerLimitReached,
    AlreadyExists,
    NotFound,
    ExportDisabled,
    RateLimited,
    TileTooLarge,
    InvalidTileCoord,
    ExportFailed,
}

impl fmt::Display for WebmapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName => f.write_str("name must be 1-32 letters, digits, '_', '-' or '.'"),
            Self::InvalidWorld => f.write_str("world name must be 1-64 characters"),
            Self::InvalidDimension => f.write_str("dimension must be 1-64 printable characters"),
            Self::InvalidLabel => f.write_str("label must be 1-64 printable characters"),
            Self::InvalidCoords => f.write_str("coordinates must be finite numbers within range"),
            Self::InvalidYaw => f.write_str("yaw must be a finite number"),
            Self::InvalidKind => f.write_str("kind must be spawn, warp, claim or custom"),
            Self::InvalidProjection => f.write_str("projection must be flat or isometric"),
            Self::InvalidPlayerName => f.write_str("player name must be 1-32 printable characters"),
            Self::WorldLimitReached => f.write_str("world tile limit reached"),
            Self::TileLimitReached => f.write_str("tile limit reached for this world"),
            Self::MarkerLimitReached => f.write_str("marker limit reached"),
            Self::PlayerLimitReached => f.write_str("player pin limit reached"),
            Self::AlreadyExists => f.write_str("a marker with that name already exists"),
            Self::NotFound => f.write_str("player pin was not found"),
            Self::ExportDisabled => f.write_str("tile export is disabled"),
            Self::RateLimited => f.write_str("tile export rate limit exceeded"),
            Self::TileTooLarge => f.write_str("tile exceeds configured size limit"),
            Self::InvalidTileCoord => f.write_str("tile coordinates are out of range"),
            Self::ExportFailed => f.write_str("tile export failed"),
        }
    }
}

impl std::error::Error for WebmapError {}

fn valid_name(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty()
        && trimmed.len() <= MAX_MARKER_NAME
        && trimmed.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-' || byte == b'.'
        })
}

fn valid_text(value: &str, max_len: usize) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty()
        && trimmed.chars().count() <= max_len
        && !trimmed.chars().any(char::is_control)
}

fn valid_coords(x: f64, y: f64, z: f64) -> bool {
    [x, y, z]
        .into_iter()
        .all(|value| value.is_finite() && value.abs() <= MAX_COORD)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Projection {
    Flat,
    #[default]
    Isometric,
}

impl Projection {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Flat => "flat",
            Self::Isometric => "isometric",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "flat" | "2d" => Some(Self::Flat),
            "isometric" | "iso" => Some(Self::Isometric),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkerKind {
    Spawn,
    Warp,
    Claim,
    #[default]
    Custom,
}

impl MarkerKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Spawn => "spawn",
            Self::Warp => "warp",
            Self::Claim => "claim",
            Self::Custom => "custom",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "spawn" => Some(Self::Spawn),
            "warp" => Some(Self::Warp),
            "claim" => Some(Self::Claim),
            "custom" | "marker" => Some(Self::Custom),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct DirtyTile {
    pub world: String,
    pub tile_x: i32,
    pub tile_z: i32,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TileView {
    pub world: String,
    pub tile_x: i32,
    pub tile_z: i32,
    pub min_block_x: i32,
    pub min_block_z: i32,
    pub max_block_x: i32,
    pub max_block_z: i32,
    pub dimension: String,
    pub projection: Projection,
    pub version: u64,
    pub dirty: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MarkerView {
    pub name: String,
    pub kind: MarkerKind,
    pub world: String,
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PlayerPinView {
    pub id: u128,
    pub name: String,
    pub world: String,
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub yaw: f64,
    pub vanish: bool,
    pub hidden: bool,
    pub visible: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TileExport {
    pub world: String,
    pub tile_x: i32,
    pub tile_z: i32,
    pub resolution: usize,
    pub path: String,
    pub bytes: usize,
}

pub struct TileExportJob {
    join: JoinHandle<Result<(), String>>,
    export: TileExport,
}

impl TileExportJob {
    #[must_use]
    pub fn export(&self) -> &TileExport {
        &self.export
    }

    pub fn join(self) -> Result<(), String> {
        match self.join.join() {
            Ok(result) => result,
            Err(_) => Err("tile export worker panicked".to_owned()),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredTile {
    tile_x: i32,
    tile_z: i32,
    version: u64,
    dirty: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredWorld {
    name: String,
    dimension: String,
    projection: Projection,
    tiles: Vec<StoredTile>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredMarker {
    name: String,
    kind: MarkerKind,
    world: String,
    x: f64,
    y: f64,
    z: f64,
    label: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    worlds: Vec<StoredWorld>,
    #[serde(default)]
    markers: Vec<StoredMarker>,
    #[serde(default)]
    total_tile_marks: u64,
    #[serde(default)]
    total_dirty_flushes: u64,
    #[serde(default)]
    total_tile_exports: u64,
    #[serde(default)]
    rejected_exports: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WebmapPanelSnapshot {
    pub plugin: String,
    pub worlds: usize,
    pub tiles: usize,
    pub dirty_tiles: usize,
    pub markers: usize,
    pub players_total: usize,
    pub players_visible: usize,
    pub total_tile_marks: u64,
    pub total_dirty_flushes: u64,
    pub total_tile_exports: u64,
    pub rejected_exports: u64,
    pub revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorldIndex {
    dimension: String,
    projection: Projection,
    tiles: BTreeMap<(i32, i32), TileRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TileRecord {
    version: u64,
    dirty: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct MarkerRecord {
    kind: MarkerKind,
    world: String,
    x: f64,
    y: f64,
    z: f64,
    label: String,
}

#[derive(Clone, Debug, PartialEq)]
struct PlayerPin {
    name: String,
    world: String,
    x: f64,
    y: f64,
    z: f64,
    yaw: f64,
    vanish: bool,
    hidden: bool,
}

impl PlayerPin {
    fn view(&self, id: PlayerId) -> PlayerPinView {
        PlayerPinView {
            id: id.0,
            name: self.name.clone(),
            world: self.world.clone(),
            x: self.x,
            y: self.y,
            z: self.z,
            yaw: self.yaw,
            vanish: self.vanish,
            hidden: self.hidden,
            visible: !self.vanish && !self.hidden,
        }
    }
}

struct WebmapState {
    config: WebmapConfig,
    worlds: BTreeMap<String, WorldIndex>,
    dirty: BTreeSet<DirtyTile>,
    markers: BTreeMap<String, MarkerRecord>,
    players: BTreeMap<PlayerId, PlayerPin>,
    export_times: VecDeque<u64>,
    total_tile_marks: u64,
    total_dirty_flushes: u64,
    total_tile_exports: u64,
    rejected_exports: u64,
    revision: u64,
}

impl Default for WebmapState {
    fn default() -> Self {
        Self {
            config: WebmapConfig::default().normalized(),
            worlds: BTreeMap::new(),
            dirty: BTreeSet::new(),
            markers: BTreeMap::new(),
            players: BTreeMap::new(),
            export_times: VecDeque::new(),
            total_tile_marks: 0,
            total_dirty_flushes: 0,
            total_tile_exports: 0,
            rejected_exports: 0,
            revision: 0,
        }
    }
}

pub struct WebmapService {
    state: Mutex<WebmapState>,
    data_dir: Mutex<Option<PathBuf>>,
    write_lock: Arc<Mutex<()>>,
    last_written_revision: Arc<Mutex<u64>>,
}

impl Default for WebmapService {
    fn default() -> Self {
        Self::new()
    }
}

impl WebmapService {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(WebmapState::default()),
            data_dir: Mutex::new(None),
            write_lock: Arc::new(Mutex::new(())),
            last_written_revision: Arc::new(Mutex::new(0)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, WebmapState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[must_use]
    pub fn config(&self) -> WebmapConfig {
        self.lock().config.clone()
    }

    pub fn replace_config(&self, config: WebmapConfig) {
        self.lock().config = config.normalized();
    }

    pub fn reload_config(&self, store: &dyn ConfigStore) -> SdkResult<WebmapConfig> {
        let config = load_config(store)?;
        self.replace_config(config.clone());
        Ok(config)
    }

    pub fn persist_config(&self, store: &dyn ConfigStore) -> SdkResult<()> {
        save_config(store, &self.config())
    }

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
        let stored = StoredState {
            version: STATE_VERSION,
            worlds: state
                .worlds
                .iter()
                .map(|(name, index)| StoredWorld {
                    name: name.clone(),
                    dimension: index.dimension.clone(),
                    projection: index.projection,
                    tiles: index
                        .tiles
                        .iter()
                        .map(|(&(tile_x, tile_z), tile)| StoredTile {
                            tile_x,
                            tile_z,
                            version: tile.version,
                            dirty: tile.dirty,
                        })
                        .collect(),
                })
                .collect(),
            markers: state
                .markers
                .iter()
                .map(|(name, marker)| StoredMarker {
                    name: name.clone(),
                    kind: marker.kind,
                    world: marker.world.clone(),
                    x: marker.x,
                    y: marker.y,
                    z: marker.z,
                    label: marker.label.clone(),
                })
                .collect(),
            total_tile_marks: state.total_tile_marks,
            total_dirty_flushes: state.total_dirty_flushes,
            total_tile_exports: state.total_tile_exports,
            rejected_exports: state.rejected_exports,
        };
        Some((dir, state.revision, stored))
    }

    pub fn load_state(&self) -> Result<bool, String> {
        let Some(dir) = self
            .data_dir
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        else {
            return Ok(false);
        };
        let path = confined_read_path(&dir, Path::new(STATE_FILE)).map_err(|e| e.to_string())?;
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err.to_string()),
        };
        let stored: StoredState =
            serde_json::from_slice(&bytes).map_err(|err| format!("invalid state: {err}"))?;
        if stored.version != STATE_VERSION {
            return Err(format!(
                "unsupported {STATE_FILE} version {} (expected {STATE_VERSION})",
                stored.version
            ));
        }
        if stored.worlds.len() > MAX_WORLDS || stored.markers.len() > MAX_MARKERS {
            return Err("persisted webmap limits exceeded".to_owned());
        }
        let mut worlds = BTreeMap::new();
        let mut dirty = BTreeSet::new();
        for world in stored.worlds {
            if !valid_text(&world.name, MAX_WORLD_NAME)
                || !valid_text(&world.dimension, MAX_DIMENSION_LEN)
                || world.tiles.len() > MAX_TILES_PER_WORLD
            {
                return Err("invalid persisted world".to_owned());
            }
            let mut tiles = BTreeMap::new();
            for tile in world.tiles {
                if tile.tile_x.abs() > MAX_TILE_COORD || tile.tile_z.abs() > MAX_TILE_COORD {
                    return Err("invalid persisted tile".to_owned());
                }
                if tiles
                    .insert(
                        (tile.tile_x, tile.tile_z),
                        TileRecord {
                            version: tile.version,
                            dirty: tile.dirty,
                        },
                    )
                    .is_some()
                {
                    return Err("duplicate persisted tile".to_owned());
                }
                if tile.dirty {
                    dirty.insert(DirtyTile {
                        world: world.name.clone(),
                        tile_x: tile.tile_x,
                        tile_z: tile.tile_z,
                    });
                }
            }
            worlds.insert(
                world.name,
                WorldIndex {
                    dimension: world.dimension,
                    projection: world.projection,
                    tiles,
                },
            );
        }
        let mut markers = BTreeMap::new();
        for marker in stored.markers {
            if !valid_name(&marker.name)
                || !valid_text(&marker.world, MAX_WORLD_NAME)
                || !valid_coords(marker.x, marker.y, marker.z)
                || !valid_text(&marker.label, MAX_LABEL_LEN)
            {
                return Err("invalid persisted marker".to_owned());
            }
            if markers.contains_key(&marker.name) {
                return Err("duplicate persisted marker".to_owned());
            }
            markers.insert(
                marker.name,
                MarkerRecord {
                    kind: marker.kind,
                    world: marker.world,
                    x: marker.x,
                    y: marker.y,
                    z: marker.z,
                    label: marker.label,
                },
            );
        }
        let mut state = self.lock();
        state.worlds = worlds;
        state.dirty = dirty;
        state.markers = markers;
        state.players.clear();
        state.export_times.clear();
        state.total_tile_marks = stored.total_tile_marks;
        state.total_dirty_flushes = stored.total_dirty_flushes;
        state.total_tile_exports = stored.total_tile_exports;
        state.rejected_exports = stored.rejected_exports;
        state.revision = state.revision.saturating_add(1);
        Ok(true)
    }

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
        let bytes = serde_json::to_vec(&stored).map_err(|err| err.to_string())?;
        let path = confined_write_path(&dir, Path::new(STATE_FILE)).map_err(|e| e.to_string())?;
        atomic_write(&path, &bytes).map_err(|e| e.to_string())?;
        *last = revision;
        Ok(())
    }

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
            let Ok(bytes) = serde_json::to_vec(&stored) else {
                return;
            };
            let Ok(path) = confined_write_path(&dir, Path::new(STATE_FILE)) else {
                return;
            };
            if atomic_write(&path, &bytes).is_ok() {
                *last = revision;
            }
        });
    }

    pub fn register_world(
        &self,
        world: &str,
        dimension: &str,
        projection: Projection,
    ) -> Result<(), WebmapError> {
        if !valid_text(world, MAX_WORLD_NAME) {
            return Err(WebmapError::InvalidWorld);
        }
        if !valid_text(dimension, MAX_DIMENSION_LEN) {
            return Err(WebmapError::InvalidDimension);
        }
        let mut state = self.lock();
        if !state.worlds.contains_key(world) && state.worlds.len() >= MAX_WORLDS {
            return Err(WebmapError::WorldLimitReached);
        }
        let index = state
            .worlds
            .entry(world.to_owned())
            .or_insert_with(|| WorldIndex {
                dimension: dimension.to_owned(),
                projection,
                tiles: BTreeMap::new(),
            });
        index.dimension = dimension.to_owned();
        index.projection = projection;
        state.revision += 1;
        drop(state);
        self.persist_state_async();
        Ok(())
    }

    pub fn mark_tile_dirty(
        &self,
        world: &str,
        block_x: i32,
        block_z: i32,
        dimension: &str,
        projection: Projection,
    ) -> Result<TileView, WebmapError> {
        if !valid_text(world, MAX_WORLD_NAME) {
            return Err(WebmapError::InvalidWorld);
        }
        if !valid_text(dimension, MAX_DIMENSION_LEN) {
            return Err(WebmapError::InvalidDimension);
        }
        let tile_x = block_x.div_euclid(TILE_BLOCKS);
        let tile_z = block_z.div_euclid(TILE_BLOCKS);
        let mut state = self.lock();
        if !state.worlds.contains_key(world) && state.worlds.len() >= MAX_WORLDS {
            return Err(WebmapError::WorldLimitReached);
        }
        let world_key = world.to_owned();
        let index = state
            .worlds
            .entry(world_key.clone())
            .or_insert_with(|| WorldIndex {
                dimension: dimension.to_owned(),
                projection,
                tiles: BTreeMap::new(),
            });
        index.dimension = dimension.to_owned();
        index.projection = projection;
        if !index.tiles.contains_key(&(tile_x, tile_z)) && index.tiles.len() >= MAX_TILES_PER_WORLD
        {
            return Err(WebmapError::TileLimitReached);
        }
        let record = index.tiles.entry((tile_x, tile_z)).or_insert(TileRecord {
            version: 0,
            dirty: false,
        });
        record.version = record.version.saturating_add(1);
        record.dirty = true;
        let version = record.version;
        let dimension_out = index.dimension.clone();
        let projection_out = index.projection;
        state.dirty.insert(DirtyTile {
            world: world_key.clone(),
            tile_x,
            tile_z,
        });
        state.total_tile_marks = state.total_tile_marks.saturating_add(1);
        state.revision = state.revision.saturating_add(1);
        let view = TileView {
            world: world_key,
            tile_x,
            tile_z,
            min_block_x: tile_x.saturating_mul(TILE_BLOCKS),
            min_block_z: tile_z.saturating_mul(TILE_BLOCKS),
            max_block_x: tile_x
                .saturating_mul(TILE_BLOCKS)
                .saturating_add(TILE_BLOCKS - 1),
            max_block_z: tile_z
                .saturating_mul(TILE_BLOCKS)
                .saturating_add(TILE_BLOCKS - 1),
            dimension: dimension_out,
            projection: projection_out,
            version,
            dirty: true,
        };
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    /// Marks the tile containing a block dirty using the world's registered metadata.
    pub fn mark_block_dirty(
        &self,
        world: &str,
        block_x: i32,
        block_z: i32,
    ) -> Result<TileView, WebmapError> {
        let (dimension, projection) = {
            let state = self.lock();
            state
                .worlds
                .get(world)
                .map(|index| (index.dimension.clone(), index.projection))
                .unwrap_or_else(|| ("minecraft:overworld".to_owned(), Projection::default()))
        };
        self.mark_tile_dirty(world, block_x, block_z, &dimension, projection)
    }

    fn world_export_meta(&self, world: &str) -> Option<(String, Projection)> {
        let state = self.lock();
        state
            .worlds
            .get(world)
            .map(|index| (index.dimension.clone(), index.projection))
    }

    fn begin_tile_export(&self, now_ms: u64) -> Result<WebmapConfig, WebmapError> {
        let mut state = self.lock();
        let config = state.config.clone();
        if !config.export_enabled {
            state.rejected_exports = state.rejected_exports.saturating_add(1);
            return Err(WebmapError::ExportDisabled);
        }
        let window_start = now_ms.saturating_sub(60_000);
        while state
            .export_times
            .front()
            .is_some_and(|timestamp| *timestamp < window_start)
        {
            state.export_times.pop_front();
        }
        if state.export_times.len() >= config.max_exports_per_minute {
            state.rejected_exports = state.rejected_exports.saturating_add(1);
            state.revision = state.revision.saturating_add(1);
            return Err(WebmapError::RateLimited);
        }
        state.export_times.push_back(now_ms);
        state.total_tile_exports = state.total_tile_exports.saturating_add(1);
        state.revision = state.revision.saturating_add(1);
        Ok(config)
    }

    /// Exports one 2D tile off the tick thread through a confined atomic file write.
    pub fn export_tile(
        &self,
        server: &mut dyn ServerContext,
        world: &str,
        tile_x: i32,
        tile_z: i32,
        now_ms: u64,
    ) -> Result<TileExportJob, WebmapError> {
        if !valid_text(world, MAX_WORLD_NAME) {
            return Err(WebmapError::InvalidWorld);
        }
        if tile_x.abs() > MAX_TILE_COORD || tile_z.abs() > MAX_TILE_COORD {
            return Err(WebmapError::InvalidTileCoord);
        }
        let config = self.begin_tile_export(now_ms)?;
        let Some((_dimension, projection)) = self.world_export_meta(world) else {
            return Err(WebmapError::InvalidWorld);
        };
        let Some(dir) = self
            .data_dir
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        else {
            return Err(WebmapError::ExportFailed);
        };
        let min_block_x = tile_x.saturating_mul(TILE_BLOCKS);
        let min_block_z = tile_z.saturating_mul(TILE_BLOCKS);
        let resolution = config.tile_resolution;
        let world_id = WorldId::new(world).map_err(|_| WebmapError::InvalidWorld)?;
        let mut pixels = Vec::with_capacity(resolution.saturating_mul(resolution));
        let mut sampled = false;
        let _ = server.with_world(&world_id, &mut |level| {
            sampled = true;
            let step = (TILE_BLOCKS as usize / resolution).max(1);
            for py in 0..resolution {
                for px in 0..resolution {
                    let bx = min_block_x.saturating_add((px * step) as i32);
                    let bz = min_block_z.saturating_add((py * step) as i32);
                    let y = level.highest_block_y(bx, bz);
                    let block = level.get_block(BlockPos::new(bx, y, bz));
                    pixels.push(block_color(&block));
                }
            }
        });
        if !sampled {
            return Err(WebmapError::ExportFailed);
        }
        let snapshot = TileSnapshot {
            world: world.to_owned(),
            tile_x,
            tile_z,
            min_block_x,
            min_block_z,
            resolution,
            projection,
            pixels,
        };
        let bytes = encode_tile(&snapshot, config.max_tile_bytes)?;
        let relative = tile_relative_path(world, tile_x, tile_z);
        let path_text = relative.to_string_lossy().replace('\\', "/");
        let byte_len = bytes.len();
        let write_dir = dir.clone();
        let write_rel = relative.clone();
        self.persist_state_async();
        let join = std::thread::spawn(move || -> Result<(), String> {
            let path = confined_write_path(&write_dir, &write_rel)
                .map_err(|err| format!("resolve tile path: {err}"))?;
            atomic_write(&path, &bytes).map_err(|err| format!("write {}: {err}", path.display()))
        });
        Ok(TileExportJob {
            join,
            export: TileExport {
                world: world.to_owned(),
                tile_x,
                tile_z,
                resolution,
                path: path_text,
                bytes: byte_len,
            },
        })
    }

    #[must_use]
    pub fn tile(&self, world: &str, tile_x: i32, tile_z: i32) -> Option<TileView> {
        let state = self.lock();
        let index = state.worlds.get(world)?;
        let record = index.tiles.get(&(tile_x, tile_z))?;
        Some(Self::tile_view(world, index, tile_x, tile_z, record))
    }

    #[must_use]
    pub fn tile_at_block(&self, world: &str, block_x: i32, block_z: i32) -> Option<TileView> {
        self.tile(
            world,
            block_x.div_euclid(TILE_BLOCKS),
            block_z.div_euclid(TILE_BLOCKS),
        )
    }

    #[must_use]
    pub fn world_tiles(&self, world: &str) -> Vec<TileView> {
        let state = self.lock();
        let Some(index) = state.worlds.get(world) else {
            return Vec::new();
        };
        index
            .tiles
            .iter()
            .map(|(&(tile_x, tile_z), record)| {
                Self::tile_view(world, index, tile_x, tile_z, record)
            })
            .collect()
    }

    fn tile_view(
        world: &str,
        index: &WorldIndex,
        tile_x: i32,
        tile_z: i32,
        record: &TileRecord,
    ) -> TileView {
        TileView {
            world: world.to_owned(),
            tile_x,
            tile_z,
            min_block_x: tile_x.saturating_mul(TILE_BLOCKS),
            min_block_z: tile_z.saturating_mul(TILE_BLOCKS),
            max_block_x: tile_x
                .saturating_mul(TILE_BLOCKS)
                .saturating_add(TILE_BLOCKS - 1),
            max_block_z: tile_z
                .saturating_mul(TILE_BLOCKS)
                .saturating_add(TILE_BLOCKS - 1),
            dimension: index.dimension.clone(),
            projection: index.projection,
            version: record.version,
            dirty: record.dirty,
        }
    }

    #[must_use]
    pub fn dirty_tiles(&self) -> Vec<DirtyTile> {
        self.lock().dirty.iter().cloned().collect()
    }

    #[must_use]
    pub fn flush_dirty(&self) -> Vec<DirtyTile> {
        let mut state = self.lock();
        let flushed: Vec<DirtyTile> = state.dirty.iter().cloned().collect();
        for tile in &flushed {
            if let Some(index) = state.worlds.get_mut(&tile.world)
                && let Some(record) = index.tiles.get_mut(&(tile.tile_x, tile.tile_z))
            {
                record.dirty = false;
            }
        }
        state.dirty.clear();
        state.total_dirty_flushes = state
            .total_dirty_flushes
            .saturating_add(flushed.len() as u64);
        if !flushed.is_empty() {
            state.revision = state.revision.saturating_add(1);
        }
        drop(state);
        if !flushed.is_empty() {
            self.persist_state_async();
        }
        flushed
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_marker(
        &self,
        name: &str,
        kind: MarkerKind,
        world: &str,
        x: f64,
        y: f64,
        z: f64,
        label: &str,
    ) -> Result<MarkerView, WebmapError> {
        if !valid_name(name) {
            return Err(WebmapError::InvalidName);
        }
        if !valid_text(world, MAX_WORLD_NAME) {
            return Err(WebmapError::InvalidWorld);
        }
        if !valid_coords(x, y, z) {
            return Err(WebmapError::InvalidCoords);
        }
        if !valid_text(label, MAX_LABEL_LEN) {
            return Err(WebmapError::InvalidLabel);
        }
        let mut state = self.lock();
        if state.markers.contains_key(name) {
            return Err(WebmapError::AlreadyExists);
        }
        if state.markers.len() >= MAX_MARKERS {
            return Err(WebmapError::MarkerLimitReached);
        }
        let record = MarkerRecord {
            kind,
            world: world.to_owned(),
            x,
            y,
            z,
            label: label.to_owned(),
        };
        let view = Self::marker_view(name, &record);
        state.markers.insert(name.to_owned(), record);
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    #[must_use]
    pub fn remove_marker(&self, name: &str) -> bool {
        let mut state = self.lock();
        let removed = state.markers.remove(name).is_some();
        if removed {
            state.revision = state.revision.saturating_add(1);
        }
        drop(state);
        if removed {
            self.persist_state_async();
        }
        removed
    }

    #[must_use]
    pub fn markers(&self) -> Vec<MarkerView> {
        self.lock()
            .markers
            .iter()
            .map(|(name, record)| Self::marker_view(name, record))
            .collect()
    }

    #[must_use]
    pub fn markers_in_world(&self, world: &str) -> Vec<MarkerView> {
        self.markers()
            .into_iter()
            .filter(|marker| marker.world == world)
            .collect()
    }

    fn marker_view(name: &str, record: &MarkerRecord) -> MarkerView {
        MarkerView {
            name: name.to_owned(),
            kind: record.kind,
            world: record.world.clone(),
            x: record.x,
            y: record.y,
            z: record.z,
            label: record.label.clone(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_player(
        &self,
        player: PlayerId,
        name: &str,
        world: &str,
        x: f64,
        y: f64,
        z: f64,
        yaw: f64,
    ) -> Result<PlayerPinView, WebmapError> {
        if !valid_text(name, MAX_PLAYER_NAME) {
            return Err(WebmapError::InvalidPlayerName);
        }
        if !valid_text(world, MAX_WORLD_NAME) {
            return Err(WebmapError::InvalidWorld);
        }
        if !valid_coords(x, y, z) {
            return Err(WebmapError::InvalidCoords);
        }
        if !yaw.is_finite() {
            return Err(WebmapError::InvalidYaw);
        }
        let mut state = self.lock();
        if !state.players.contains_key(&player) && state.players.len() >= MAX_PLAYERS {
            return Err(WebmapError::PlayerLimitReached);
        }
        let (vanish, hidden) = state
            .players
            .get(&player)
            .map(|pin| (pin.vanish, pin.hidden))
            .unwrap_or((false, false));
        let pin = PlayerPin {
            name: name.to_owned(),
            world: world.to_owned(),
            x,
            y,
            z,
            yaw,
            vanish,
            hidden,
        };
        let view = pin.view(player);
        state.players.insert(player, pin);
        state.revision = state.revision.saturating_add(1);
        Ok(view)
    }

    pub fn set_player_vanish(&self, player: PlayerId, vanish: bool) -> Result<bool, WebmapError> {
        let mut state = self.lock();
        let Some(pin) = state.players.get_mut(&player) else {
            return Err(WebmapError::NotFound);
        };
        let previous = pin.vanish;
        pin.vanish = vanish;
        if previous != vanish {
            state.revision = state.revision.saturating_add(1);
        }
        Ok(vanish)
    }

    pub fn set_player_hidden(&self, player: PlayerId, hidden: bool) -> Result<bool, WebmapError> {
        let mut state = self.lock();
        let Some(pin) = state.players.get_mut(&player) else {
            return Err(WebmapError::NotFound);
        };
        let previous = pin.hidden;
        pin.hidden = hidden;
        if previous != hidden {
            state.revision = state.revision.saturating_add(1);
        }
        Ok(hidden)
    }

    #[must_use]
    pub fn remove_player(&self, player: PlayerId) -> bool {
        let mut state = self.lock();
        let removed = state.players.remove(&player).is_some();
        if removed {
            state.revision = state.revision.saturating_add(1);
        }
        removed
    }

    #[must_use]
    pub fn players(&self) -> Vec<PlayerPinView> {
        self.lock()
            .players
            .iter()
            .map(|(id, pin)| pin.view(*id))
            .collect()
    }

    #[must_use]
    pub fn visible_players(&self) -> Vec<PlayerPinView> {
        self.players()
            .into_iter()
            .filter(|pin| pin.visible)
            .collect()
    }

    #[must_use]
    pub fn panel_snapshot(&self) -> WebmapPanelSnapshot {
        let state = self.lock();
        let tiles: usize = state.worlds.values().map(|index| index.tiles.len()).sum();
        let players_total = state.players.len();
        let players_visible = state
            .players
            .values()
            .filter(|pin| !pin.vanish && !pin.hidden)
            .count();
        WebmapPanelSnapshot {
            plugin: PLUGIN_NAME.to_owned(),
            worlds: state.worlds.len(),
            tiles,
            dirty_tiles: state.dirty.len(),
            markers: state.markers.len(),
            players_total,
            players_visible,
            total_tile_marks: state.total_tile_marks,
            total_dirty_flushes: state.total_dirty_flushes,
            total_tile_exports: state.total_tile_exports,
            rejected_exports: state.rejected_exports,
            revision: state.revision,
        }
    }

    #[must_use]
    pub fn panel_snapshot_json(&self) -> String {
        serde_json::to_string(&self.panel_snapshot()).unwrap_or_else(|_| "{}".to_owned())
    }

    #[must_use]
    pub fn panel_descriptor(&self) -> PanelDescriptor {
        let snapshot = self.panel_snapshot();
        let lines = vec![
            format!(
                "index: worlds={} tiles={} dirty={}",
                snapshot.worlds, snapshot.tiles, snapshot.dirty_tiles
            ),
            format!(
                "overlay: markers={} players={} visible={}",
                snapshot.markers, snapshot.players_total, snapshot.players_visible
            ),
        ];
        PanelDescriptor::new(PLUGIN_NAME, Component::text("Sunrise Webmap"))
            .with_revision(snapshot.revision)
            .with_widgets(vec![
                PanelWidget::metric("worlds", snapshot.worlds as f64),
                PanelWidget::metric("tiles", snapshot.tiles as f64),
                PanelWidget::metric("dirty_tiles", snapshot.dirty_tiles as f64),
                PanelWidget::metric("markers", snapshot.markers as f64),
                PanelWidget::metric("players_total", snapshot.players_total as f64),
                PanelWidget::metric("players_visible", snapshot.players_visible as f64),
                PanelWidget::log(lines),
            ])
    }
}

struct TileSnapshot {
    world: String,
    tile_x: i32,
    tile_z: i32,
    min_block_x: i32,
    min_block_z: i32,
    resolution: usize,
    projection: Projection,
    pixels: Vec<String>,
}

fn block_color(block: &BlockState) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in block.material.to_string().bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let r = 64 + ((hash >> 16) & 0x7f) as u8;
    let g = 64 + ((hash >> 8) & 0x7f) as u8;
    let b = 64 + (hash & 0x7f) as u8;
    format!("#{r:02x}{g:02x}{b:02x}")
}

fn encode_tile(snapshot: &TileSnapshot, max_bytes: usize) -> Result<Vec<u8>, WebmapError> {
    let value = serde_json::json!({
        "format": 1,
        "world": &snapshot.world,
        "tile_x": snapshot.tile_x,
        "tile_z": snapshot.tile_z,
        "min_block_x": snapshot.min_block_x,
        "min_block_z": snapshot.min_block_z,
        "resolution": snapshot.resolution,
        "projection": snapshot.projection.as_str(),
        "pixels": &snapshot.pixels,
    });
    let bytes = serde_json::to_vec(&value).map_err(|_| WebmapError::ExportFailed)?;
    if bytes.len() > max_bytes {
        return Err(WebmapError::TileTooLarge);
    }
    Ok(bytes)
}

fn tile_relative_path(world: &str, tile_x: i32, tile_z: i32) -> PathBuf {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(world.len() * 2);
    for byte in world.bytes() {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    PathBuf::from("tiles")
        .join(encoded)
        .join(format!("{tile_x}_{tile_z}.json"))
}

fn update_player_pin(service: &WebmapService, server: &mut dyn ServerContext, player_id: PlayerId) {
    let mut snapshot: Option<(String, String, f64, f64, f64, f64, bool)> = None;
    let _ = server.with_player(player_id, &mut |player| {
        let location = player.location();
        snapshot = Some((
            player.name().to_owned(),
            location.world.as_str().to_owned(),
            location.x,
            location.y,
            location.z,
            f64::from(location.yaw),
            player.is_vanished(),
        ));
    });
    if let Some((name, world, x, y, z, yaw, vanished)) = snapshot
        && service
            .update_player(player_id, &name, &world, x, y, z, yaw)
            .is_ok()
    {
        let _ = service.set_player_vanish(player_id, vanished);
    }
}

fn register_events(ctx: &mut PluginContext<'_>, service: Arc<WebmapService>) {
    let join_service = Arc::clone(&service);
    ctx.subscribe::<PlayerJoinEvent>(EventPriority::Normal, move |event, server| {
        update_player_pin(&join_service, server, event.player);
    });
    let move_service = Arc::clone(&service);
    ctx.subscribe::<PlayerMoveEvent>(EventPriority::Normal, move |event, server| {
        if event.cancelled {
            return;
        }
        let mut snapshot: Option<(String, bool)> = None;
        let _ = server.with_player(event.player, &mut |player| {
            snapshot = Some((player.name().to_owned(), player.is_vanished()));
        });
        if let Some((name, vanished)) = snapshot
            && move_service
                .update_player(
                    event.player,
                    &name,
                    event.to.world.as_str(),
                    event.to.x,
                    event.to.y,
                    event.to.z,
                    f64::from(event.to.yaw),
                )
                .is_ok()
        {
            let _ = move_service.set_player_vanish(event.player, vanished);
        }
    });
    let quit_service = Arc::clone(&service);
    ctx.subscribe::<PlayerQuitEvent>(EventPriority::Normal, move |event, _server| {
        let _ = quit_service.remove_player(event.player);
    });
    let break_service = Arc::clone(&service);
    ctx.subscribe::<BlockBreakEvent>(EventPriority::Normal, move |event, _server| {
        if event.cancelled {
            return;
        }
        let _ = break_service.mark_block_dirty(event.world.as_str(), event.pos.x, event.pos.z);
    });
    let place_service = Arc::clone(&service);
    ctx.subscribe::<BlockPlaceEvent>(EventPriority::Normal, move |event, _server| {
        if event.cancelled {
            return;
        }
        let _ = place_service.mark_block_dirty(event.world.as_str(), event.pos.x, event.pos.z);
    });
}

pub fn plugin_meta() -> PluginMeta {
    PluginMeta::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION")).with_api_version(ApiVersion::new(8, 0))
}

pub struct SunriseWebmapPlugin {
    meta: PluginMeta,
    service: Arc<WebmapService>,
}

impl SunriseWebmapPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self::with_service(Arc::new(WebmapService::new()))
    }

    #[must_use]
    pub fn with_service(service: Arc<WebmapService>) -> Self {
        Self {
            meta: plugin_meta(),
            service,
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<WebmapService> {
        Arc::clone(&self.service)
    }

    #[must_use]
    pub fn panel_descriptor(&self) -> PanelDescriptor {
        self.service.panel_descriptor()
    }

    #[must_use]
    pub fn panel_snapshot_json(&self) -> String {
        self.service.panel_snapshot_json()
    }
}

impl Default for SunriseWebmapPlugin {
    fn default() -> Self {
        Self::new()
    }
}

fn parse_coord(raw: &str) -> Option<f64> {
    raw.parse::<f64>().ok().filter(|value| value.is_finite())
}

fn refresh_players_from_server(service: &WebmapService, server: &mut dyn ServerContext) {
    for player_id in server.online_player_ids() {
        let mut snapshot: Option<(String, String, f64, f64, f64, f64, bool)> = None;
        let _ = server.with_player(player_id, &mut |player| {
            let location = player.location();
            snapshot = Some((
                player.name().to_owned(),
                location.world.as_str().to_owned(),
                location.x,
                location.y,
                location.z,
                f64::from(location.yaw),
                player.is_vanished(),
            ));
        });
        if let Some((name, world, x, y, z, yaw, vanished)) = snapshot
            && service
                .update_player(player_id, &name, &world, x, y, z, yaw)
                .is_ok()
        {
            let _ = service.set_player_vanish(player_id, vanished);
        }
    }
}

fn handle_webmap_command(
    service: &WebmapService,
    ctx: &CommandContext<'_>,
    server: &mut dyn ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(sub) = ctx.args.first().map(String::as_str) else {
        let usage = format!(
            "{WEBMAP_PREFIX} Usage: /webmap <status|markers|addmarker|delmarker|players|dirty|flush|export|exporttile|reload>"
        );
        sink.send_message(&usage);
        return CommandResult::Usage(usage);
    };
    let required = if sub == "exporttile" {
        EXPORT_PERMISSION
    } else {
        ADMIN_PERMISSION
    };
    if !ctx.actor.has_permission(server.permissions(), required) {
        let message = format!("{WEBMAP_PREFIX} You do not have permission to use /webmap {sub}.");
        sink.send_message(&message);
        return CommandResult::Denied(message);
    }
    match sub {
        "status" => {
            let snapshot = service.panel_snapshot();
            let message = format!(
                "{WEBMAP_PREFIX} worlds={} tiles={} dirty={} markers={} players={}/{}",
                snapshot.worlds,
                snapshot.tiles,
                snapshot.dirty_tiles,
                snapshot.markers,
                snapshot.players_visible,
                snapshot.players_total
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "markers" => {
            let markers = service.markers();
            let message = if markers.is_empty() {
                format!("{WEBMAP_PREFIX} No markers configured.")
            } else {
                let names: Vec<String> = markers
                    .iter()
                    .map(|marker| {
                        format!(
                            "{} [{}] @ {}",
                            marker.name,
                            marker.kind.as_str(),
                            marker.world
                        )
                    })
                    .collect();
                format!("{WEBMAP_PREFIX} Markers: {}", names.join(", "))
            };
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "addmarker" => {
            let (
                Some(name),
                Some(kind_arg),
                Some(world),
                Some(x_arg),
                Some(y_arg),
                Some(z_arg),
                Some(label),
            ) = (
                ctx.args.get(1),
                ctx.args.get(2),
                ctx.args.get(3),
                ctx.args.get(4),
                ctx.args.get(5),
                ctx.args.get(6),
                ctx.args.get(7),
            )
            else {
                let usage = format!(
                    "{WEBMAP_PREFIX} Usage: /webmap addmarker <name> <spawn|warp|claim|custom> <world> <x> <y> <z> <label>"
                );
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let Some(kind) = MarkerKind::from_name(kind_arg) else {
                let message = format!("{WEBMAP_PREFIX} {}", WebmapError::InvalidKind);
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let (Some(x), Some(y), Some(z)) =
                (parse_coord(x_arg), parse_coord(y_arg), parse_coord(z_arg))
            else {
                let message = format!("{WEBMAP_PREFIX} {}", WebmapError::InvalidCoords);
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            match service.add_marker(name, kind, world, x, y, z, label) {
                Ok(marker) => {
                    let message = format!(
                        "{WEBMAP_PREFIX} Added {} marker '{}' in {} ({:.1}, {:.1}, {:.1}).",
                        marker.kind.as_str(),
                        marker.name,
                        marker.world,
                        marker.x,
                        marker.y,
                        marker.z
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{WEBMAP_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "delmarker" => {
            let Some(name) = ctx.args.get(1) else {
                let usage = format!("{WEBMAP_PREFIX} Usage: /webmap delmarker <name>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let removed = service.remove_marker(name);
            let message = if removed {
                format!("{WEBMAP_PREFIX} Removed marker '{name}'.")
            } else {
                format!("{WEBMAP_PREFIX} Marker '{name}' was not found.")
            };
            sink.send_message(&message);
            if removed {
                CommandResult::Ok(Some(message))
            } else {
                CommandResult::Error(message)
            }
        }
        "players" => {
            refresh_players_from_server(service, server);
            let players = service.visible_players();
            let message = if players.is_empty() {
                format!("{WEBMAP_PREFIX} No visible players.")
            } else {
                let pins: Vec<String> = players
                    .iter()
                    .map(|pin| {
                        format!(
                            "{} @ {} ({:.1}, {:.1}, {:.1})",
                            pin.name, pin.world, pin.x, pin.y, pin.z
                        )
                    })
                    .collect();
                format!("{WEBMAP_PREFIX} Visible players: {}", pins.join(", "))
            };
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "dirty" => {
            let dirty = service.dirty_tiles();
            let message = if dirty.is_empty() {
                format!("{WEBMAP_PREFIX} No dirty tiles queued.")
            } else {
                let tiles: Vec<String> = dirty
                    .iter()
                    .map(|tile| format!("{}:{}:{}", tile.world, tile.tile_x, tile.tile_z))
                    .collect();
                format!("{WEBMAP_PREFIX} Dirty tiles: {}", tiles.join(", "))
            };
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "flush" => {
            let flushed = service.flush_dirty();
            let message = format!("{WEBMAP_PREFIX} Flushed {} dirty tile(s).", flushed.len());
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "exporttile" => {
            let (Some(world), Some(tile_x_arg), Some(tile_z_arg)) =
                (ctx.args.get(1), ctx.args.get(2), ctx.args.get(3))
            else {
                let usage =
                    format!("{WEBMAP_PREFIX} Usage: /webmap exporttile <world> <tile_x> <tile_z>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let (Ok(tile_x), Ok(tile_z)) = (tile_x_arg.parse::<i32>(), tile_z_arg.parse::<i32>())
            else {
                let message = format!("{WEBMAP_PREFIX} Tile coordinates must be integers.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            match service.export_tile(server, world, tile_x, tile_z, current_millis()) {
                Ok(job) => {
                    let export = job.export().clone();
                    let message = format!(
                        "{WEBMAP_PREFIX} Queued 2D tile export {} ({} bytes, {}x{} px).",
                        export.path, export.bytes, export.resolution, export.resolution
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{WEBMAP_PREFIX} Export failed: {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "reload" => {
            let store = ScopedConfigStore::new(server.config(), PLUGIN_NAME);
            match service.reload_config(&store) {
                Ok(config) => {
                    let message = format!(
                        "{WEBMAP_PREFIX} Reloaded {CONFIG_PATH} (export_enabled={}, resolution={}, max_tile_bytes={}, max_exports_per_minute={})",
                        config.export_enabled,
                        config.tile_resolution,
                        config.max_tile_bytes,
                        config.max_exports_per_minute
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{WEBMAP_PREFIX} Reload failed: {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "export" => {
            let json = service.panel_snapshot_json();
            let message = format!(
                "{WEBMAP_PREFIX} Exported {} bytes of snapshot data.",
                json.len()
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(json))
        }
        other => {
            let message = format!("{WEBMAP_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&message);
            CommandResult::Usage(message)
        }
    }
}

impl Plugin for SunriseWebmapPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let config_result = {
            let store = ctx.config();
            let loaded = load_config(&store);
            if !store.exists(CONFIG_PATH) {
                let config = WebmapConfig::default().normalized();
                save_config(&store, &config)?;
                Ok(config)
            } else {
                loaded
            }
        };
        let config = match config_result {
            Ok(config) => config,
            Err(err) => {
                ctx.logger().warn(
                    PLUGIN_NAME,
                    &format!("failed to load config, using defaults: {err}"),
                );
                WebmapConfig::default().normalized()
            }
        };
        self.service.replace_config(config);
        self.service.set_data_dir(ctx.data_dir());
        if let Err(err) = self.service.load_state() {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to load state: {err}"));
        }
        let service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("webmap")
                .alias("map")
                .description("Manage web map tiles, markers and player pins")
                .usage("/webmap <status|markers|addmarker|delmarker|players|dirty|flush|export|exporttile|reload>")
                .subcommand(CommandSpec::new("status").permission(ADMIN_PERMISSION))
                .subcommand(CommandSpec::new("markers").permission(ADMIN_PERMISSION))
                .subcommand(
                    CommandSpec::new("addmarker").permission(ADMIN_PERMISSION)
                        .arg(ArgSpec::required("name"))
                        .arg(ArgSpec::required("kind"))
                        .arg(ArgSpec::required("world"))
                        .arg(ArgSpec::required("x"))
                        .arg(ArgSpec::required("y"))
                        .arg(ArgSpec::required("z"))
                        .arg(ArgSpec::required("label").with_type(ArgumentType::GreedyString)),
                )
                .subcommand(CommandSpec::new("delmarker").permission(ADMIN_PERMISSION).arg(ArgSpec::required("name")))
                .subcommand(CommandSpec::new("players").permission(ADMIN_PERMISSION))
                .subcommand(CommandSpec::new("dirty").permission(ADMIN_PERMISSION))
                .subcommand(CommandSpec::new("flush").permission(ADMIN_PERMISSION))
                .subcommand(CommandSpec::new("export").permission(ADMIN_PERMISSION))
                .subcommand(
                    CommandSpec::new("exporttile").permission(EXPORT_PERMISSION)
                        .arg(ArgSpec::required("world"))
                        .arg(ArgSpec::required("tile_x"))
                        .arg(ArgSpec::required("tile_z")),
                )
                .subcommand(CommandSpec::new("reload").permission(ADMIN_PERMISSION)),
            Box::new(move |command_ctx, server, sink| {
                handle_webmap_command(&service, command_ctx, server, sink)
            }),
        )?;
        register_events(ctx, Arc::clone(&self.service));
        ctx.register_service(Arc::clone(&self.service))?;
        ctx.logger().info(PLUGIN_NAME, "enabled");
        Ok(())
    }

    fn on_disable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let persist_result = {
            let store = ctx.config();
            self.service.persist_config(&store)
        };
        if let Err(err) = persist_result {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to persist config: {err}"));
        }
        if let Err(err) = self.service.persist_state() {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to persist state: {err}"));
        }
        ctx.logger().info(PLUGIN_NAME, "disabled");
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    use sunrise_plugin_sdk::live_host::LiveServerHost;
    use sunrise_plugin_sdk::manager::{PluginManager, PluginState};

    fn ok<T, E: fmt::Display>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("unexpected error: {err}"),
        }
    }

    fn player(id: u128) -> PlayerId {
        PlayerId::new(id)
    }

    #[test]
    fn tile_index_floor_division_and_dirty_queue() {
        let service = WebmapService::new();
        let positive = ok(service.mark_tile_dirty(
            "world",
            512,
            1023,
            "minecraft:overworld",
            Projection::Isometric,
        ));
        assert_eq!((positive.tile_x, positive.tile_z), (2, 3));
        assert_eq!(positive.min_block_x, 512);
        assert_eq!(positive.max_block_z, 1023);
        assert_eq!(positive.version, 1);
        assert_eq!(positive.projection, Projection::Isometric);

        let negative = ok(service.mark_tile_dirty(
            "world",
            -1,
            -257,
            "minecraft:overworld",
            Projection::Isometric,
        ));
        assert_eq!((negative.tile_x, negative.tile_z), (-1, -2));
        assert_eq!(negative.min_block_x, -256);
        assert_eq!(negative.max_block_z, -257);

        ok(service.mark_tile_dirty(
            "world",
            520,
            1000,
            "minecraft:overworld",
            Projection::Isometric,
        ));
        let dirty = service.dirty_tiles();
        assert_eq!(dirty.len(), 2);
        let tile = ok(service.tile("world", 2, 3).ok_or("missing tile"));
        assert_eq!(tile.version, 2);
        assert!(tile.dirty);
        assert_eq!(
            service.tile_at_block("world", 600, 1000),
            Some(tile.clone())
        );

        let flushed = service.flush_dirty();
        assert_eq!(flushed.len(), 2);
        assert!(service.dirty_tiles().is_empty());
        let tile = ok(service.tile("world", 2, 3).ok_or("missing tile"));
        assert!(!tile.dirty);
        assert!(service.flush_dirty().is_empty());

        assert_eq!(
            service.mark_tile_dirty("", 0, 0, "overworld", Projection::Flat),
            Err(WebmapError::InvalidWorld)
        );
        assert_eq!(
            service.mark_tile_dirty("world", 0, 0, "", Projection::Flat),
            Err(WebmapError::InvalidDimension)
        );
        assert_eq!(Projection::from_name("2d"), Some(Projection::Flat));
        assert_eq!(Projection::from_name("nope"), None);
    }

    #[test]
    fn world_registration_and_limits() {
        let service = WebmapService::new();
        ok(service.register_world("world", "minecraft:overworld", Projection::Flat));
        ok(service.register_world("world", "minecraft:overworld", Projection::Isometric));
        let tile = ok(service.mark_tile_dirty(
            "world",
            0,
            0,
            "minecraft:overworld",
            Projection::Isometric,
        ));
        assert_eq!(tile.projection, Projection::Isometric);
        assert!(service.world_tiles("world").len() == 1);
        assert!(service.world_tiles("missing").is_empty());
        assert_eq!(
            service.register_world("", "overworld", Projection::Flat),
            Err(WebmapError::InvalidWorld)
        );
        assert_eq!(
            service.register_world("world2", "", Projection::Flat),
            Err(WebmapError::InvalidDimension)
        );
    }

    #[test]
    fn markers_validation_and_crud() {
        let service = WebmapService::new();
        let marker = ok(service.add_marker(
            "spawn",
            MarkerKind::Spawn,
            "world",
            0.5,
            64.0,
            -12.5,
            "Server spawn",
        ));
        assert_eq!(marker.kind, MarkerKind::Spawn);
        assert_eq!(marker.label, "Server spawn");
        assert_eq!(
            service.add_marker(
                "spawn",
                MarkerKind::Warp,
                "world",
                0.0,
                64.0,
                0.0,
                "duplicate"
            ),
            Err(WebmapError::AlreadyExists)
        );
        ok(service.add_marker(
            "shop",
            MarkerKind::Warp,
            "world_nether",
            1.0,
            70.0,
            2.0,
            "Nether shop",
        ));
        assert_eq!(service.markers().len(), 2);
        assert_eq!(service.markers_in_world("world").len(), 1);
        assert_eq!(service.markers_in_world("world_nether").len(), 1);
        assert!(service.remove_marker("spawn"));
        assert!(!service.remove_marker("spawn"));

        assert_eq!(
            service.add_marker(
                "bad name",
                MarkerKind::Custom,
                "world",
                0.0,
                0.0,
                0.0,
                "label"
            ),
            Err(WebmapError::InvalidName)
        );
        assert_eq!(
            service.add_marker(
                "ok",
                MarkerKind::Custom,
                "world",
                f64::NAN,
                0.0,
                0.0,
                "label"
            ),
            Err(WebmapError::InvalidCoords)
        );
        assert_eq!(
            service.add_marker("ok", MarkerKind::Custom, "world", 0.0, 0.0, 0.0, " "),
            Err(WebmapError::InvalidLabel)
        );
        assert_eq!(MarkerKind::from_name("claim"), Some(MarkerKind::Claim));
        assert_eq!(MarkerKind::from_name("bogus"), None);
    }

    #[test]
    fn player_pins_respect_vanish_and_hidden() {
        let service = WebmapService::new();
        let visible = ok(service.update_player(player(1), "Steve", "world", 1.0, 64.0, 2.0, 90.0));
        assert!(visible.visible);
        ok(service.update_player(player(2), "Alex", "world", 3.0, 65.0, 4.0, 180.0));
        ok(service.update_player(player(3), "Herobrine", "world", 5.0, 66.0, 6.0, 0.0));
        assert_eq!(service.visible_players().len(), 3);

        assert_eq!(service.set_player_vanish(player(2), true), Ok(true));
        assert_eq!(service.set_player_hidden(player(3), true), Ok(true));
        let visible_ids: Vec<u128> = service.visible_players().iter().map(|pin| pin.id).collect();
        assert_eq!(visible_ids, vec![1]);
        assert_eq!(service.players().len(), 3);
        let snapshot = service.panel_snapshot();
        assert_eq!(snapshot.players_total, 3);
        assert_eq!(snapshot.players_visible, 1);

        let updated = ok(service.update_player(player(2), "Alex", "world", 7.0, 64.0, 8.0, 10.0));
        assert!(updated.vanish);
        assert!(!updated.visible);
        assert_eq!(service.set_player_vanish(player(2), false), Ok(false));
        assert_eq!(service.visible_players().len(), 2);
        assert!(service.remove_player(player(3)));
        assert!(!service.remove_player(player(3)));
        assert_eq!(
            service.set_player_hidden(player(99), true),
            Err(WebmapError::NotFound)
        );
        assert_eq!(
            service.update_player(player(4), "", "world", 0.0, 0.0, 0.0, 0.0),
            Err(WebmapError::InvalidPlayerName)
        );
        assert_eq!(
            service.update_player(player(4), "Bob", "world", 0.0, 0.0, 0.0, f64::INFINITY),
            Err(WebmapError::InvalidYaw)
        );
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sunrise-webmap-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    fn test_host_with_world(dir: &Path) -> (LiveServerHost, WorldId) {
        use sunrise_plugin_sdk::item::MaterialId;
        use sunrise_plugin_sdk::world::{MockWorld, World};

        let world = ok(WorldId::new("world"));
        let mut mock_world = MockWorld::new(world.clone());
        let stone = BlockState::new(MaterialId::vanilla("stone"));
        ok(mock_world.set_block(BlockPos::new(0, 64, 0), stone.clone()));
        ok(mock_world.set_block(BlockPos::new(16, 70, 16), stone));
        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.to_path_buf());
        host.server_mut().add_world(mock_world);
        (host, world)
    }

    #[test]
    fn crash_restart_restores_worlds_tiles_markers_and_stats() {
        let dir = temp_dir("restart");
        let service = WebmapService::new();
        service.set_data_dir(dir.clone());
        ok(service.register_world("world", "minecraft:overworld", Projection::Isometric));
        ok(service.mark_tile_dirty(
            "world",
            512,
            1023,
            "minecraft:overworld",
            Projection::Isometric,
        ));
        ok(service.add_marker("spawn", MarkerKind::Spawn, "world", 1.0, 64.0, 2.0, "Spawn"));
        service.persist_state().expect("persist");

        let restarted = WebmapService::new();
        restarted.set_data_dir(dir.clone());
        assert!(ok(restarted.load_state()));
        assert_eq!(restarted.markers().len(), 1);
        assert_eq!(restarted.world_tiles("world").len(), 1);
        assert_eq!(restarted.dirty_tiles().len(), 1);
        assert_eq!(restarted.panel_snapshot().total_tile_marks, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tile_export_writes_confined_2d_json_and_enforces_caps_and_rate() {
        let dir = temp_dir("export");
        let (mut host, _world) = test_host_with_world(&dir);
        let service = WebmapService::new();
        service.set_data_dir(dir.clone());
        service.replace_config(WebmapConfig {
            tile_resolution: 8,
            max_tile_bytes: 262_144,
            max_exports_per_minute: 1,
            export_enabled: true,
        });
        ok(service.register_world("world", "minecraft:overworld", Projection::Isometric));
        let job = ok(service.export_tile(&mut host, "world", 0, 0, 1_000));
        let export = job.export().clone();
        assert_eq!(export.resolution, 8);
        assert_eq!(export.path, "tiles/776f726c64/0_0.json");
        job.join().expect("join export");
        let path = dir.join(&export.path);
        assert!(path.exists());
        let raw = std::fs::read(&path).expect("read tile");
        let value: serde_json::Value = ok(serde_json::from_slice(&raw));
        assert_eq!(value["world"], "world");
        assert_eq!(value["resolution"], 8);
        assert_eq!(value["pixels"].as_array().map(Vec::len), Some(64));
        assert!(matches!(
            service.export_tile(&mut host, "world", 1, 0, 2_000),
            Err(WebmapError::RateLimited)
        ));
        let later = ok(service.export_tile(&mut host, "world", 1, 0, 61_001));
        later.join().expect("later export");
        assert_eq!(service.panel_snapshot().total_tile_exports, 2);
        assert_eq!(service.panel_snapshot().rejected_exports, 1);

        service.replace_config(WebmapConfig {
            tile_resolution: 32,
            max_tile_bytes: 1_024,
            max_exports_per_minute: 10,
            export_enabled: true,
        });
        assert!(matches!(
            service.export_tile(&mut host, "world", 2, 0, 61_002),
            Err(WebmapError::TileTooLarge)
        ));
        assert!(matches!(
            service.export_tile(&mut host, "missing", 0, 0, 61_003),
            Err(WebmapError::InvalidWorld)
        ));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn tile_export_rejects_symlinked_destinations() {
        let dir = temp_dir("symlink");
        let outside = temp_dir("outside");
        let (mut host, _world) = test_host_with_world(&dir);
        std::os::unix::fs::symlink(&outside, dir.join("tiles")).expect("symlink");
        let service = WebmapService::new();
        service.set_data_dir(dir.clone());
        service.replace_config(WebmapConfig {
            tile_resolution: 8,
            max_tile_bytes: 262_144,
            max_exports_per_minute: 10,
            export_enabled: true,
        });
        ok(service.register_world("world", "minecraft:overworld", Projection::Isometric));
        let job = ok(service.export_tile(&mut host, "world", 0, 0, 1_000));
        assert!(job.join().is_err());
        assert!(!outside.join("tiles").exists());
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(outside);
    }

    #[test]
    fn join_move_block_and_quit_hooks_update_tiles_and_pins() {
        use sunrise_plugin_sdk::entity::EquipmentSlot;
        use sunrise_plugin_sdk::event::{dispatch_event, dispatch_event_observe};
        use sunrise_plugin_sdk::events::block::{BlockBreakEvent, BlockPlaceEvent};
        use sunrise_plugin_sdk::events::player::{
            PlayerJoinEvent, PlayerMoveEvent, PlayerQuitEvent,
        };
        use sunrise_plugin_sdk::item::MaterialId;
        use sunrise_plugin_sdk::player::MockPlayer;
        use sunrise_plugin_sdk::spatial::Location;
        use sunrise_plugin_sdk::world::BlockState;

        let dir = temp_dir("hooks");
        let (mut host, world) = test_host_with_world(&dir);
        let plugin = SunriseWebmapPlugin::new();
        let service = plugin.service();
        let mut manager = PluginManager::new();
        assert!(manager.register(Box::new(plugin)).is_ok());
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let player = player(7);
        host.server_mut().add_player(MockPlayer::new(
            player,
            "Steve",
            Location::at(world.clone(), 1.0, 64.0, 2.0),
        ));
        ok(dispatch_event_observe(
            &mut host,
            &mut PlayerJoinEvent {
                player,
                join_message: None,
            },
        ));
        assert_eq!(service.visible_players().len(), 1);
        let mut tile_event = BlockBreakEvent {
            pos: BlockPos::new(20, 64, 20),
            world: world.clone(),
            block: BlockState::new(MaterialId::vanilla("stone")),
            player,
            drop_items: true,
            exp_to_drop: 0,
            cancelled: false,
        };
        ok(dispatch_event(&mut host, &mut tile_event));
        let mut place = BlockPlaceEvent {
            pos: BlockPos::new(20, 64, 20),
            world: world.clone(),
            block: BlockState::new(MaterialId::vanilla("stone")),
            replaced_state: BlockState::air(),
            player,
            hand: EquipmentSlot::Hand,
            cancelled: false,
        };
        ok(dispatch_event(&mut host, &mut place));
        assert!(!service.dirty_tiles().is_empty());
        assert!(service.panel_snapshot().total_tile_marks >= 2);
        let dest = Location::at(world, 30.0, 65.0, 40.0);
        let mut move_event = PlayerMoveEvent {
            player,
            from: Location::at(ok(WorldId::new("world")), 1.0, 64.0, 2.0),
            to: dest,
            cancelled: false,
        };
        ok(dispatch_event(&mut host, &mut move_event));
        let pin = service.visible_players().into_iter().next().expect("pin");
        assert_eq!((pin.x, pin.y, pin.z), (30.0, 65.0, 40.0));
        ok(dispatch_event_observe(
            &mut host,
            &mut PlayerQuitEvent {
                player,
                quit_message: None,
            },
        ));
        assert!(service.visible_players().is_empty());
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn config_round_trip_is_normalized() {
        use sunrise_plugin_sdk::config::MemoryConfigStore;

        let store = MemoryConfigStore::new();
        let config = WebmapConfig {
            export_enabled: false,
            tile_resolution: 1,
            max_tile_bytes: 99_999_999,
            max_exports_per_minute: 0,
        };
        let normalized = config.clone().normalized();
        assert_eq!(normalized.tile_resolution, 8);
        assert_eq!(normalized.max_tile_bytes, MAX_TILE_BYTES_LIMIT);
        assert_eq!(normalized.max_exports_per_minute, 1);
        ok(save_config(&store, &config));
        assert_eq!(ok(load_config(&store)), normalized);
    }

    #[test]
    fn snapshot_json_and_lifecycle() {
        let service = WebmapService::new();
        ok(service.mark_tile_dirty(
            "SecretWorldName",
            0,
            0,
            "minecraft:overworld",
            Projection::Isometric,
        ));
        ok(service.add_marker(
            "secret_spawn",
            MarkerKind::Spawn,
            "SecretWorldName",
            0.0,
            64.0,
            0.0,
            "SecretMarkerLabel",
        ));
        ok(service.update_player(
            player(42),
            "SecretPlayerName",
            "SecretWorldName",
            0.0,
            64.0,
            0.0,
            0.0,
        ));
        let snapshot = service.panel_snapshot();
        assert_eq!(snapshot.plugin, PLUGIN_NAME);
        assert_eq!(snapshot.worlds, 1);
        assert_eq!(snapshot.tiles, 1);
        assert_eq!(snapshot.dirty_tiles, 1);
        assert_eq!(snapshot.markers, 1);
        assert_eq!(snapshot.players_total, 1);
        assert_eq!(snapshot.players_visible, 1);
        let json = service.panel_snapshot_json();
        let value: serde_json::Value = ok(serde_json::from_str(&json));
        assert_eq!(value["plugin"], PLUGIN_NAME);
        assert_eq!(value["tiles"], 1);
        for secret in [
            "SecretWorldName",
            "SecretMarkerLabel",
            "SecretPlayerName",
            "secret_spawn",
        ] {
            assert!(!json.contains(secret));
        }
        let descriptor = format!("{:?}", service.panel_descriptor());
        for secret in ["SecretWorldName", "SecretMarkerLabel", "SecretPlayerName"] {
            assert!(!descriptor.contains(secret));
        }

        let dir = temp_dir("lifecycle");
        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        let mut manager = PluginManager::new();
        assert!(
            manager
                .register(Box::new(SunriseWebmapPlugin::new()))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }
}
