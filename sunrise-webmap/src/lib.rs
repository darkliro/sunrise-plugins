#![forbid(unsafe_code)]
//! `sunrise-webmap`: per-world tile index, markers, player pins and panel export.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
pub const DIRTY_JOURNAL_FILE: &str = "dirty-chunks.jsonl";
pub const MAX_DIRTY_JOURNAL_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_DIRTY_JOURNAL_ENTRIES: usize = 100_000;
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
pub const MAX_LIVE_MARKERS: usize = 4_096;
pub const MAX_LIVE_ID: usize = 64;
pub const MAX_COORD: f64 = 30_000_000.0;
pub const MAX_ZOOM_LEVEL: u8 = 4;
pub const BASE_ZOOM_LEVEL: u8 = 4;
pub const MAX_HTTP_REQUEST_BYTES: usize = 8_192;
pub const MAX_HTTP_HEADER_COUNT: usize = 64;
pub const MAX_HTTP_QUERY_LEN: usize = 512;
pub const DEFAULT_HTTP_BIND: &str = "127.0.0.1:8787";
pub const DEFAULT_HTTP_RATE_LIMIT: usize = 120;
pub const DEFAULT_HTTP_MAX_RESPONSE_BYTES: usize = 262_144;
pub const MAX_HTTP_MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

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
    pub http_enabled: bool,
    pub http_bind: String,
    pub http_auth_token: String,
    pub http_rate_limit_per_minute: usize,
    pub http_max_response_bytes: usize,
    pub http_cors_origin: String,
}

impl Default for WebmapConfig {
    fn default() -> Self {
        Self {
            export_enabled: true,
            tile_resolution: DEFAULT_TILE_RESOLUTION,
            max_tile_bytes: 262_144,
            max_exports_per_minute: 12,
            http_enabled: false,
            http_bind: DEFAULT_HTTP_BIND.to_owned(),
            http_auth_token: String::new(),
            http_rate_limit_per_minute: DEFAULT_HTTP_RATE_LIMIT,
            http_max_response_bytes: DEFAULT_HTTP_MAX_RESPONSE_BYTES,
            http_cors_origin: "*".to_owned(),
        }
    }
}

impl WebmapConfig {
    #[must_use]
    pub fn normalized(mut self) -> Self {
        self.tile_resolution = self.tile_resolution.clamp(8, MAX_TILE_RESOLUTION);
        self.max_tile_bytes = self.max_tile_bytes.clamp(1_024, MAX_TILE_BYTES_LIMIT);
        self.max_exports_per_minute = self.max_exports_per_minute.clamp(1, 120);
        self.http_rate_limit_per_minute = self.http_rate_limit_per_minute.clamp(1, 10_000);
        self.http_max_response_bytes = self
            .http_max_response_bytes
            .clamp(1_024, MAX_HTTP_MAX_RESPONSE_BYTES);
        self.http_bind = self.http_bind.trim().to_owned();
        if self.http_bind.is_empty() {
            self.http_bind = DEFAULT_HTTP_BIND.to_owned();
        }
        self.http_cors_origin = self.http_cors_origin.trim().to_owned();
        if self.http_cors_origin.is_empty() || !valid_header_value(&self.http_cors_origin) {
            self.http_cors_origin = "*".to_owned();
        }
        self.http_auth_token = self.http_auth_token.trim().to_owned();
        if self.http_auth_token.chars().count() > 128 || !valid_header_value(&self.http_auth_token)
        {
            self.http_auth_token.clear();
        }
        self
    }

    #[must_use]
    pub fn validate_bind(&self) -> bool {
        self.http_bind.parse::<SocketAddr>().is_ok() || self.http_bind.to_socket_addrs().is_ok()
    }
}

fn valid_header_value(value: &str) -> bool {
    !value.is_empty()
        && !value
            .bytes()
            .any(|byte| byte == b'\r' || byte == b'\n' || byte == 0)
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
    JournalFailed,
    HttpFailed,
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
            Self::JournalFailed => f.write_str("dirty chunk journal failed"),
            Self::HttpFailed => f.write_str("http endpoint failed"),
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
pub enum Palette {
    #[default]
    TopDown,
    Isometric,
}

impl Palette {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TopDown => "top_down",
            Self::Isometric => "isometric",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "top_down" | "topdown" | "top-down" | "flat" | "2d" => Some(Self::TopDown),
            "isometric" | "iso" => Some(Self::Isometric),
            _ => None,
        }
    }

    #[must_use]
    pub const fn from_projection(projection: Projection) -> Self {
        match projection {
            Projection::Flat => Self::TopDown,
            Projection::Isometric => Self::Isometric,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirtyJournalEntry {
    pub world: String,
    pub tile_x: i32,
    pub tile_z: i32,
    pub version: u64,
}

pub struct DirtyFlushJob {
    join: JoinHandle<Result<usize, String>>,
    flushed: Vec<DirtyTile>,
}

impl DirtyFlushJob {
    #[must_use]
    pub fn flushed(&self) -> &[DirtyTile] {
        &self.flushed
    }

    pub fn join(self) -> Result<usize, String> {
        match self.join.join() {
            Ok(result) => result,
            Err(_) => Err("dirty journal worker panicked".to_owned()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZoomTileView {
    pub world: String,
    pub zoom: u8,
    pub tile_x: i32,
    pub tile_z: i32,
    pub span_blocks: i32,
    pub min_block_x: i32,
    pub min_block_z: i32,
    pub max_block_x: i32,
    pub max_block_z: i32,
    pub version: u64,
    pub dirty: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveMarkerKind {
    WorldGuard,
    Claims,
    Homes,
    Warps,
    Players,
}

impl LiveMarkerKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WorldGuard => "worldguard",
            Self::Claims => "claims",
            Self::Homes => "homes",
            Self::Warps => "warps",
            Self::Players => "players",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "worldguard" | "wg" | "regions" => Some(Self::WorldGuard),
            "claims" | "claim" => Some(Self::Claims),
            "homes" | "home" => Some(Self::Homes),
            "warps" | "warp" => Some(Self::Warps),
            "players" | "player" => Some(Self::Players),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LiveMarker {
    pub source: LiveMarkerKind,
    pub id: String,
    pub world: String,
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LiveMarkerInput {
    pub id: String,
    pub world: String,
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    #[must_use]
    pub fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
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
    pub palette: Palette,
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
struct StoredZoomTile {
    zoom: u8,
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
    #[serde(default)]
    zoom_tiles: Vec<StoredZoomTile>,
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
    pub zoom_tiles: usize,
    pub dirty_tiles: usize,
    pub markers: usize,
    pub live_markers: usize,
    pub players_total: usize,
    pub players_visible: usize,
    pub total_tile_marks: u64,
    pub total_dirty_flushes: u64,
    pub total_tile_exports: u64,
    pub rejected_exports: u64,
    pub http_requests: u64,
    pub http_rejected: u64,
    pub revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WorldIndex {
    dimension: String,
    projection: Projection,
    tiles: BTreeMap<(i32, i32), TileRecord>,
    zoom_tiles: BTreeMap<(u8, i32, i32), TileRecord>,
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
    live_markers: BTreeMap<(LiveMarkerKind, String), MarkerRecord>,
    players: BTreeMap<PlayerId, PlayerPin>,
    export_times: VecDeque<u64>,
    http_times: VecDeque<u64>,
    total_tile_marks: u64,
    total_dirty_flushes: u64,
    total_tile_exports: u64,
    rejected_exports: u64,
    http_requests: u64,
    http_rejected: u64,
    revision: u64,
}

impl Default for WebmapState {
    fn default() -> Self {
        Self {
            config: WebmapConfig::default().normalized(),
            worlds: BTreeMap::new(),
            dirty: BTreeSet::new(),
            markers: BTreeMap::new(),
            live_markers: BTreeMap::new(),
            players: BTreeMap::new(),
            export_times: VecDeque::new(),
            http_times: VecDeque::new(),
            total_tile_marks: 0,
            total_dirty_flushes: 0,
            total_tile_exports: 0,
            rejected_exports: 0,
            http_requests: 0,
            http_rejected: 0,
            revision: 0,
        }
    }
}

struct HttpRuntime {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    addr: SocketAddr,
}

pub struct WebmapService {
    state: Mutex<WebmapState>,
    data_dir: Mutex<Option<PathBuf>>,
    write_lock: Arc<Mutex<()>>,
    last_written_revision: Arc<Mutex<u64>>,
    http_runtime: Mutex<Option<HttpRuntime>>,
}

impl Drop for WebmapService {
    fn drop(&mut self) {
        if let Ok(runtime) = self.http_runtime.get_mut()
            && let Some(runtime) = runtime.take()
        {
            runtime.stop.store(true, Ordering::Relaxed);
            if let Some(join) = runtime.join {
                let _ = join.join();
            }
        }
    }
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
            http_runtime: Mutex::new(None),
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
                    zoom_tiles: index
                        .zoom_tiles
                        .iter()
                        .map(|(&(zoom, tile_x, tile_z), tile)| StoredZoomTile {
                            zoom,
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
                || world.zoom_tiles.len() > MAX_TILES_PER_WORLD * 2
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
            let mut zoom_tiles = BTreeMap::new();
            for tile in world.zoom_tiles {
                if tile.zoom > MAX_ZOOM_LEVEL
                    || tile.tile_x.abs() > MAX_TILE_COORD
                    || tile.tile_z.abs() > MAX_TILE_COORD
                {
                    return Err("invalid persisted zoom tile".to_owned());
                }
                if zoom_tiles
                    .insert(
                        (tile.zoom, tile.tile_x, tile.tile_z),
                        TileRecord {
                            version: tile.version,
                            dirty: tile.dirty,
                        },
                    )
                    .is_some()
                {
                    return Err("duplicate persisted zoom tile".to_owned());
                }
            }
            worlds.insert(
                world.name,
                WorldIndex {
                    dimension: world.dimension,
                    projection: world.projection,
                    tiles,
                    zoom_tiles,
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
        let journal_entries = read_dirty_journal_entries(&dir)?;
        let mut state = self.lock();
        state.worlds = worlds;
        state.dirty = dirty;
        state.markers = markers;
        state.live_markers.clear();
        state.players.clear();
        state.export_times.clear();
        state.http_times.clear();
        state.total_tile_marks = stored.total_tile_marks;
        state.total_dirty_flushes = stored.total_dirty_flushes;
        state.total_tile_exports = stored.total_tile_exports;
        state.rejected_exports = stored.rejected_exports;
        for entry in journal_entries {
            let Some(index) = state.worlds.get_mut(&entry.world) else {
                continue;
            };
            let record = index
                .tiles
                .entry((entry.tile_x, entry.tile_z))
                .or_insert(TileRecord {
                    version: entry.version,
                    dirty: true,
                });
            record.version = record.version.max(entry.version);
            record.dirty = true;
            let mut zoom_x = entry.tile_x;
            let mut zoom_z = entry.tile_z;
            for level in (0..BASE_ZOOM_LEVEL).rev() {
                zoom_x = zoom_x.div_euclid(2);
                zoom_z = zoom_z.div_euclid(2);
                let parent =
                    index
                        .zoom_tiles
                        .entry((level, zoom_x, zoom_z))
                        .or_insert(TileRecord {
                            version: entry.version,
                            dirty: true,
                        });
                parent.version = parent.version.max(entry.version);
                parent.dirty = true;
            }
            state.dirty.insert(DirtyTile {
                world: entry.world,
                tile_x: entry.tile_x,
                tile_z: entry.tile_z,
            });
        }
        recompute_zoom_dirty(&mut state);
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
                zoom_tiles: BTreeMap::new(),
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
                zoom_tiles: BTreeMap::new(),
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
        let mut zoom_x = tile_x;
        let mut zoom_z = tile_z;
        for level in (0..BASE_ZOOM_LEVEL).rev() {
            zoom_x = zoom_x.div_euclid(2);
            zoom_z = zoom_z.div_euclid(2);
            let parent = index
                .zoom_tiles
                .entry((level, zoom_x, zoom_z))
                .or_insert(TileRecord {
                    version: 0,
                    dirty: false,
                });
            parent.version = parent.version.saturating_add(1);
            parent.dirty = true;
        }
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
        let palette = Palette::from_projection(projection);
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
                    pixels.push(block_color_for_palette(&block, palette));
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
            palette,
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
                palette,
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
        recompute_zoom_dirty(&mut state);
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

    /// Flushes dirty tiles to the append-only JSONL dirty journal off the tick thread.
    pub fn flush_dirty_off_tick(&self, _now_ms: u64) -> Result<DirtyFlushJob, WebmapError> {
        let Some(dir) = self
            .data_dir
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        else {
            return Err(WebmapError::JournalFailed);
        };
        let entries = {
            let mut state = self.lock();
            let flushed: Vec<DirtyTile> = state.dirty.iter().cloned().collect();
            let mut entries = Vec::with_capacity(flushed.len());
            for tile in &flushed {
                let version = state
                    .worlds
                    .get(&tile.world)
                    .and_then(|index| index.tiles.get(&(tile.tile_x, tile.tile_z)))
                    .map(|record| record.version)
                    .unwrap_or(0);
                entries.push(DirtyJournalEntry {
                    world: tile.world.clone(),
                    tile_x: tile.tile_x,
                    tile_z: tile.tile_z,
                    version,
                });
                if let Some(index) = state.worlds.get_mut(&tile.world)
                    && let Some(record) = index.tiles.get_mut(&(tile.tile_x, tile.tile_z))
                {
                    record.dirty = false;
                }
            }
            state.dirty.clear();
            recompute_zoom_dirty(&mut state);
            state.total_dirty_flushes = state
                .total_dirty_flushes
                .saturating_add(flushed.len() as u64);
            if !flushed.is_empty() {
                state.revision = state.revision.saturating_add(1);
            }
            (flushed, entries)
        };
        let (flushed, entries) = entries;
        if !flushed.is_empty() {
            self.persist_state_async();
        }
        let join = std::thread::spawn(move || {
            if entries.is_empty() {
                return Ok(0);
            }
            append_dirty_journal(&dir, &entries)?;
            Ok(entries.len())
        });
        Ok(DirtyFlushJob { join, flushed })
    }

    #[must_use]
    pub fn zoom_tile(
        &self,
        world: &str,
        zoom: u8,
        tile_x: i32,
        tile_z: i32,
    ) -> Option<ZoomTileView> {
        let state = self.lock();
        let index = state.worlds.get(world)?;
        if zoom > MAX_ZOOM_LEVEL {
            return None;
        }
        if zoom == BASE_ZOOM_LEVEL {
            let record = index.tiles.get(&(tile_x, tile_z))?;
            return Some(zoom_tile_view(world, zoom, tile_x, tile_z, record));
        }
        let record = index.zoom_tiles.get(&(zoom, tile_x, tile_z))?;
        Some(zoom_tile_view(world, zoom, tile_x, tile_z, record))
    }

    #[must_use]
    pub fn zoom_tiles(&self, world: &str, zoom: u8) -> Vec<ZoomTileView> {
        let state = self.lock();
        let Some(index) = state.worlds.get(world) else {
            return Vec::new();
        };
        if zoom > MAX_ZOOM_LEVEL {
            return Vec::new();
        }
        if zoom == BASE_ZOOM_LEVEL {
            return index
                .tiles
                .iter()
                .map(|(&(tile_x, tile_z), record)| {
                    zoom_tile_view(world, zoom, tile_x, tile_z, record)
                })
                .collect();
        }
        index
            .zoom_tiles
            .iter()
            .filter(|((level, _, _), _)| *level == zoom)
            .map(|(&(level, tile_x, tile_z), record)| {
                zoom_tile_view(world, level, tile_x, tile_z, record)
            })
            .collect()
    }

    #[must_use]
    pub fn zoom_pyramid(&self, world: &str) -> Vec<ZoomTileView> {
        let mut tiles = Vec::new();
        for zoom in 0..=MAX_ZOOM_LEVEL {
            tiles.extend(self.zoom_tiles(world, zoom));
        }
        tiles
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

    fn live_marker_view(source: LiveMarkerKind, id: &str, record: &MarkerRecord) -> LiveMarker {
        LiveMarker {
            source,
            id: id.to_owned(),
            world: record.world.clone(),
            x: record.x,
            y: record.y,
            z: record.z,
            label: record.label.clone(),
        }
    }

    fn validate_live_input(input: &LiveMarkerInput) -> Result<(), WebmapError> {
        if !valid_name(&input.id) || input.id.len() > MAX_LIVE_ID {
            return Err(WebmapError::InvalidName);
        }
        if !valid_text(&input.world, MAX_WORLD_NAME) {
            return Err(WebmapError::InvalidWorld);
        }
        if !valid_coords(input.x, input.y, input.z) {
            return Err(WebmapError::InvalidCoords);
        }
        if !valid_text(&input.label, MAX_LABEL_LEN) {
            return Err(WebmapError::InvalidLabel);
        }
        Ok(())
    }

    /// Replaces every live marker published by an external integration source.
    pub fn set_live_markers(
        &self,
        source: LiveMarkerKind,
        markers: Vec<LiveMarkerInput>,
    ) -> Result<usize, WebmapError> {
        if source == LiveMarkerKind::Players {
            return Err(WebmapError::InvalidKind);
        }
        let mut validated = Vec::with_capacity(markers.len());
        for input in markers {
            Self::validate_live_input(&input)?;
            validated.push(input);
        }
        let mut state = self.lock();
        let existing_other = state
            .live_markers
            .keys()
            .filter(|(kind, _)| *kind != source)
            .count();
        if existing_other + validated.len() > MAX_LIVE_MARKERS {
            return Err(WebmapError::MarkerLimitReached);
        }
        state.live_markers.retain(|(kind, _), _| *kind != source);
        let kind = match source {
            LiveMarkerKind::WorldGuard | LiveMarkerKind::Claims => MarkerKind::Claim,
            LiveMarkerKind::Homes | LiveMarkerKind::Warps => MarkerKind::Warp,
            LiveMarkerKind::Players => MarkerKind::Custom,
        };
        for input in &validated {
            state.live_markers.insert(
                (source, input.id.clone()),
                MarkerRecord {
                    kind,
                    world: input.world.clone(),
                    x: input.x,
                    y: input.y,
                    z: input.z,
                    label: input.label.clone(),
                },
            );
        }
        state.revision = state.revision.saturating_add(1);
        Ok(validated.len())
    }

    pub fn upsert_live_marker(
        &self,
        source: LiveMarkerKind,
        input: LiveMarkerInput,
    ) -> Result<LiveMarker, WebmapError> {
        if source == LiveMarkerKind::Players {
            return Err(WebmapError::InvalidKind);
        }
        Self::validate_live_input(&input)?;
        let mut state = self.lock();
        let key = (source, input.id.clone());
        if !state.live_markers.contains_key(&key) && state.live_markers.len() >= MAX_LIVE_MARKERS {
            return Err(WebmapError::MarkerLimitReached);
        }
        let kind = match source {
            LiveMarkerKind::WorldGuard | LiveMarkerKind::Claims => MarkerKind::Claim,
            LiveMarkerKind::Homes | LiveMarkerKind::Warps => MarkerKind::Warp,
            LiveMarkerKind::Players => MarkerKind::Custom,
        };
        let record = MarkerRecord {
            kind,
            world: input.world.clone(),
            x: input.x,
            y: input.y,
            z: input.z,
            label: input.label.clone(),
        };
        let view = Self::live_marker_view(source, &input.id, &record);
        state.live_markers.insert(key, record);
        state.revision = state.revision.saturating_add(1);
        Ok(view)
    }

    pub fn clear_live_markers(&self, source: LiveMarkerKind) {
        let mut state = self.lock();
        let before = state.live_markers.len();
        state.live_markers.retain(|(kind, _), _| *kind != source);
        if state.live_markers.len() != before {
            state.revision = state.revision.saturating_add(1);
        }
    }

    #[must_use]
    pub fn live_markers(&self) -> Vec<LiveMarker> {
        let state = self.lock();
        let mut markers: Vec<LiveMarker> = state
            .live_markers
            .iter()
            .map(|((source, id), record)| Self::live_marker_view(*source, id, record))
            .collect();
        for (player_id, pin) in &state.players {
            if pin.vanish || pin.hidden {
                continue;
            }
            markers.push(LiveMarker {
                source: LiveMarkerKind::Players,
                id: format!("player_{}", player_id.0),
                world: pin.world.clone(),
                x: pin.x,
                y: pin.y,
                z: pin.z,
                label: pin.name.clone(),
            });
        }
        markers
    }

    #[must_use]
    pub fn live_markers_in_world(&self, world: &str) -> Vec<LiveMarker> {
        self.live_markers()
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
        let zoom_tiles: usize = state
            .worlds
            .values()
            .map(|index| index.zoom_tiles.len())
            .sum();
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
            zoom_tiles,
            dirty_tiles: state.dirty.len(),
            markers: state.markers.len(),
            live_markers: state.live_markers.len() + players_visible,
            players_total,
            players_visible,
            total_tile_marks: state.total_tile_marks,
            total_dirty_flushes: state.total_dirty_flushes,
            total_tile_exports: state.total_tile_exports,
            rejected_exports: state.rejected_exports,
            http_requests: state.http_requests,
            http_rejected: state.http_rejected,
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
                "overlay: markers={} live={} players={} visible={}",
                snapshot.markers,
                snapshot.live_markers,
                snapshot.players_total,
                snapshot.players_visible
            ),
            format!(
                "http: requests={} rejected={}",
                snapshot.http_requests, snapshot.http_rejected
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

    fn begin_http_request(&self, now_ms: u64) -> Result<WebmapConfig, HttpResponse> {
        let config = self.config();
        let mut state = self.lock();
        state.http_requests = state.http_requests.saturating_add(1);
        let window_start = now_ms.saturating_sub(60_000);
        while state
            .http_times
            .front()
            .is_some_and(|timestamp| *timestamp < window_start)
        {
            state.http_times.pop_front();
        }
        if state.http_times.len() >= config.http_rate_limit_per_minute {
            state.http_rejected = state.http_rejected.saturating_add(1);
            state.revision = state.revision.saturating_add(1);
            drop(state);
            return Err(http_response(
                &config,
                429,
                "application/json",
                b"{\"error\":\"rate_limited\"}".to_vec(),
                vec![("Retry-After".to_owned(), "60".to_owned())],
            ));
        }
        state.http_times.push_back(now_ms);
        drop(state);
        Ok(config)
    }

    /// Handles one bounded, read-only HTTP API request without blocking the tick thread.
    #[must_use]
    pub fn handle_http_request(
        &self,
        method: &str,
        target: &str,
        headers: &[(String, String)],
        now_ms: u64,
    ) -> HttpResponse {
        let config = match self.begin_http_request(now_ms) {
            Ok(config) => config,
            Err(response) => return response,
        };
        let method = method.trim().to_ascii_uppercase();
        if method == "OPTIONS" {
            return http_response(
                &config,
                204,
                "text/plain; charset=utf-8",
                Vec::new(),
                vec![("Access-Control-Max-Age".to_owned(), "600".to_owned())],
            );
        }
        if method != "GET" && method != "HEAD" {
            return http_response(
                &config,
                405,
                "application/json",
                b"{\"error\":\"method_not_allowed\"}".to_vec(),
                vec![("Allow".to_owned(), "GET, HEAD, OPTIONS".to_owned())],
            );
        }
        if target.len() > MAX_HTTP_REQUEST_BYTES {
            return http_response(
                &config,
                414,
                "application/json",
                b"{\"error\":\"target_too_long\"}".to_vec(),
                Vec::new(),
            );
        }
        let (raw_path, raw_query) = match target.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (target, None),
        };
        if raw_query.is_some_and(|query| query.len() > MAX_HTTP_QUERY_LEN) {
            return http_response(
                &config,
                414,
                "application/json",
                b"{\"error\":\"query_too_long\"}".to_vec(),
                Vec::new(),
            );
        }
        let Some(path) = percent_decode(raw_path, 1024, false) else {
            return http_response(
                &config,
                400,
                "application/json",
                b"{\"error\":\"invalid_path\"}".to_vec(),
                Vec::new(),
            );
        };
        if !path.starts_with('/') || path.contains('\\') || path.contains('\0') {
            return http_response(
                &config,
                400,
                "application/json",
                b"{\"error\":\"invalid_path\"}".to_vec(),
                Vec::new(),
            );
        }
        let segments: Vec<&str> = path.split('/').skip(1).collect();
        if segments
            .iter()
            .any(|segment| *segment == ".." || *segment == ".")
        {
            return http_response(
                &config,
                400,
                "application/json",
                b"{\"error\":\"invalid_path\"}".to_vec(),
                Vec::new(),
            );
        }
        if !self.http_authorized(&config, headers, raw_query) {
            return http_response(
                &config,
                401,
                "application/json",
                b"{\"error\":\"unauthorized\"}".to_vec(),
                vec![(
                    "WWW-Authenticate".to_owned(),
                    "Bearer realm=\"sunrise-webmap\"".to_owned(),
                )],
            );
        }
        let limit = parse_limit(raw_query, 200, 1_000);
        match segments.as_slice() {
            [] => http_json_response(
                &config,
                200,
                &serde_json::json!({
                    "plugin": PLUGIN_NAME,
                    "read_only": true,
                    "endpoints": [
                        "/healthz",
                        "/api/v1/status",
                        "/api/v1/worlds",
                        "/api/v1/markers",
                        "/api/v1/players",
                        "/api/v1/live",
                        "/api/v1/worlds/{world}/tiles/{zoom}",
                        "/api/v1/worlds/{world}/tiles/{zoom}/{x}/{z}",
                        "/api/v1/tiles/{world}/{tile_x}/{tile_z}"
                    ]
                }),
            ),
            ["healthz"] => http_json_response(
                &config,
                200,
                &serde_json::json!({"status": "ok", "plugin": PLUGIN_NAME}),
            ),
            ["api", "v1", "status"] => http_json_response(&config, 200, &self.panel_snapshot()),
            ["api", "v1", "worlds"] => {
                let worlds = {
                    let state = self.lock();
                    state
                        .worlds
                        .iter()
                        .map(|(name, index)| {
                            serde_json::json!({
                                "name": name,
                                "dimension": index.dimension,
                                "projection": index.projection.as_str(),
                                "tiles": index.tiles.len(),
                                "zoom_tiles": index.zoom_tiles.len(),
                            })
                        })
                        .collect::<Vec<_>>()
                };
                http_json_response(&config, 200, &serde_json::json!({"worlds": worlds}))
            }
            ["api", "v1", "markers"] => {
                let world_filter = query_value(raw_query, "world");
                let markers: Vec<MarkerView> = self
                    .markers()
                    .into_iter()
                    .filter(|marker| {
                        world_filter
                            .as_deref()
                            .is_none_or(|world| marker.world == world)
                    })
                    .take(limit)
                    .collect();
                http_json_response(&config, 200, &serde_json::json!({"markers": markers}))
            }
            ["api", "v1", "players"] => http_json_response(
                &config,
                200,
                &serde_json::json!({"players": self.visible_players()}),
            ),
            ["api", "v1", "live"] => http_json_response(
                &config,
                200,
                &serde_json::json!({"live": self.live_markers()}),
            ),
            ["api", "v1", "worlds", world, "markers"] => {
                let Some(world) = valid_route_world(world) else {
                    return http_error(&config, 400, "invalid_world");
                };
                let markers: Vec<MarkerView> = self
                    .markers_in_world(world)
                    .into_iter()
                    .take(limit)
                    .collect();
                http_json_response(&config, 200, &serde_json::json!({"markers": markers}))
            }
            ["api", "v1", "worlds", world, "tiles", zoom] => {
                let Some(world) = valid_route_world(world) else {
                    return http_error(&config, 400, "invalid_world");
                };
                let Ok(zoom) = zoom.parse::<u8>() else {
                    return http_error(&config, 400, "invalid_zoom");
                };
                if zoom > MAX_ZOOM_LEVEL {
                    return http_error(&config, 400, "invalid_zoom");
                }
                let tiles: Vec<ZoomTileView> = self
                    .zoom_tiles(world, zoom)
                    .into_iter()
                    .take(limit)
                    .collect();
                http_json_response(
                    &config,
                    200,
                    &serde_json::json!({"world": world, "zoom": zoom, "tiles": tiles}),
                )
            }
            ["api", "v1", "worlds", world, "tiles", zoom, x, z] => {
                let Some(world) = valid_route_world(world) else {
                    return http_error(&config, 400, "invalid_world");
                };
                let (Ok(zoom), Ok(tile_x), Ok(tile_z)) =
                    (zoom.parse::<u8>(), x.parse::<i32>(), z.parse::<i32>())
                else {
                    return http_error(&config, 400, "invalid_tile");
                };
                if zoom > MAX_ZOOM_LEVEL
                    || tile_x.abs() > MAX_TILE_COORD
                    || tile_z.abs() > MAX_TILE_COORD
                {
                    return http_error(&config, 400, "invalid_tile");
                }
                match self.zoom_tile(world, zoom, tile_x, tile_z) {
                    Some(tile) => http_json_response(&config, 200, &tile),
                    None => http_error(&config, 404, "tile_not_found"),
                }
            }
            ["api", "v1", "tiles", world, x, z] => {
                let Some(world) = valid_route_world(world) else {
                    return http_error(&config, 400, "invalid_world");
                };
                let (Ok(tile_x), Ok(tile_z)) = (x.parse::<i32>(), z.parse::<i32>()) else {
                    return http_error(&config, 400, "invalid_tile");
                };
                if tile_x.abs() > MAX_TILE_COORD || tile_z.abs() > MAX_TILE_COORD {
                    return http_error(&config, 400, "invalid_tile");
                }
                match self.read_exported_tile(world, tile_x, tile_z, &config) {
                    Ok(body) => http_response(&config, 200, "application/json", body, Vec::new()),
                    Err(status) => http_error(&config, status, "tile_file_unavailable"),
                }
            }
            _ => http_error(&config, 404, "not_found"),
        }
    }

    fn http_authorized(
        &self,
        config: &WebmapConfig,
        headers: &[(String, String)],
        raw_query: Option<&str>,
    ) -> bool {
        if config.http_auth_token.is_empty() {
            return true;
        }
        let expected = config.http_auth_token.as_bytes();
        for (name, value) in headers {
            if name.eq_ignore_ascii_case("authorization") {
                let trimmed = value.trim();
                if let Some(token) = trimmed
                    .strip_prefix("Bearer ")
                    .or_else(|| trimmed.strip_prefix("bearer "))
                    && constant_time_eq(token.as_bytes(), expected)
                {
                    return true;
                }
            }
            if name.eq_ignore_ascii_case("x-webmap-token")
                && constant_time_eq(value.trim().as_bytes(), expected)
            {
                return true;
            }
        }
        query_value(raw_query, "token")
            .is_some_and(|token| constant_time_eq(token.as_bytes(), expected))
    }

    fn read_exported_tile(
        &self,
        world: &str,
        tile_x: i32,
        tile_z: i32,
        config: &WebmapConfig,
    ) -> Result<Vec<u8>, u16> {
        let dir = self
            .data_dir
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or(404u16)?;
        let relative = tile_relative_path(world, tile_x, tile_z);
        let path = confined_read_path(&dir, &relative).map_err(|_| 404u16)?;
        let metadata = std::fs::metadata(&path).map_err(|_| 404u16)?;
        if !metadata.is_file() || metadata.len() > config.http_max_response_bytes as u64 {
            return Err(413);
        }
        std::fs::read(&path).map_err(|_| 404u16)
    }

    /// Starts the read-only HTTP JSON endpoint on the configured bind address.
    pub fn start_http(service: &Arc<Self>) -> Result<SocketAddr, WebmapError> {
        let bind = service.config().http_bind;
        Self::start_http_on(service, &bind)
    }

    /// Starts the endpoint on an explicit bind address (tests use `127.0.0.1:0`).
    pub fn start_http_on(service: &Arc<Self>, bind: &str) -> Result<SocketAddr, WebmapError> {
        service.stop_http();
        let listener = TcpListener::bind(bind).map_err(|_| WebmapError::HttpFailed)?;
        listener
            .set_nonblocking(true)
            .map_err(|_| WebmapError::HttpFailed)?;
        let addr = listener.local_addr().map_err(|_| WebmapError::HttpFailed)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let weak_service = Arc::downgrade(service);
        let join = std::thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _peer)) => {
                        if let Some(service) = weak_service.upgrade() {
                            handle_http_connection(&service, stream);
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        let mut runtime = service
            .http_runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *runtime = Some(HttpRuntime {
            stop,
            join: Some(join),
            addr,
        });
        Ok(addr)
    }

    pub fn stop_http(&self) {
        let runtime = self
            .http_runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(mut runtime) = runtime {
            runtime.stop.store(true, Ordering::Relaxed);
            if let Some(join) = runtime.join.take() {
                let _ = join.join();
            }
        }
    }

    #[must_use]
    pub fn http_addr(&self) -> Option<SocketAddr> {
        self.http_runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|runtime| runtime.addr)
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn http_error(config: &WebmapConfig, status: u16, code: &str) -> HttpResponse {
    let body = serde_json::to_vec(&serde_json::json!({"error": code}))
        .unwrap_or_else(|_| b"{\"error\":\"internal\"}".to_vec());
    http_response(config, status, "application/json", body, Vec::new())
}

fn http_json_response<T: Serialize>(config: &WebmapConfig, status: u16, value: &T) -> HttpResponse {
    let body = serde_json::to_vec(value)
        .unwrap_or_else(|_| b"{\"error\":\"serialization_failed\"}".to_vec());
    http_response(config, status, "application/json", body, Vec::new())
}

fn http_response(
    config: &WebmapConfig,
    status: u16,
    content_type: &str,
    mut body: Vec<u8>,
    extra: Vec<(String, String)>,
) -> HttpResponse {
    if body.len() > config.http_max_response_bytes && status < 400 {
        body = b"{\"error\":\"response_too_large\"}".to_vec();
        return http_response(config, 413, "application/json", body, Vec::new());
    }
    let mut headers = vec![
        (
            "Access-Control-Allow-Origin".to_owned(),
            config.http_cors_origin.clone(),
        ),
        ("Vary".to_owned(), "Origin".to_owned()),
        (
            "Access-Control-Allow-Methods".to_owned(),
            "GET, HEAD, OPTIONS".to_owned(),
        ),
        (
            "Access-Control-Allow-Headers".to_owned(),
            "Authorization, Content-Type, X-Webmap-Token".to_owned(),
        ),
        ("X-Content-Type-Options".to_owned(), "nosniff".to_owned()),
        ("Cache-Control".to_owned(), "no-store".to_owned()),
        ("Content-Type".to_owned(), content_type.to_owned()),
        ("Content-Length".to_owned(), body.len().to_string()),
    ];
    headers.extend(extra);
    HttpResponse {
        status,
        headers,
        body,
    }
}

fn percent_decode(raw: &str, max_len: usize, plus_as_space: bool) -> Option<String> {
    if raw.len() > max_len {
        return None;
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                if index + 2 >= bytes.len() {
                    return None;
                }
                let high = hex_value(bytes[index + 1])?;
                let low = hex_value(bytes[index + 2])?;
                out.push((high << 4) | low);
                index += 3;
            }
            b'+' if plus_as_space => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn query_value(raw_query: Option<&str>, key: &str) -> Option<String> {
    let query = raw_query?;
    for pair in query.split('&') {
        let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        let decoded_key = percent_decode(raw_key, MAX_HTTP_QUERY_LEN, true)?;
        if decoded_key == key {
            return percent_decode(raw_value, MAX_HTTP_QUERY_LEN, true);
        }
    }
    None
}

fn parse_limit(raw_query: Option<&str>, default: usize, max: usize) -> usize {
    query_value(raw_query, "limit")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(default)
        .clamp(1, max)
}

fn valid_route_world(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_WORLD_NAME
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    Some(trimmed)
}

fn handle_http_connection(service: &WebmapService, mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    let mut too_large = false;
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                if buffer.len() > MAX_HTTP_REQUEST_BYTES {
                    too_large = true;
                    break;
                }
                if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => return,
        }
    }
    let now_ms = current_millis();
    let config = service.config();
    let response = if too_large {
        http_error(&config, 413, "request_too_large")
    } else {
        match parse_http_request(&buffer) {
            Some((method, target, headers)) => {
                service.handle_http_request(&method, &target, &headers, now_ms)
            }
            None => http_error(&config, 400, "malformed_request"),
        }
    };
    let reason = match response.status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        414 => "URI Too Long",
        429 => "Too Many Requests",
        _ => "Error",
    };
    let mut payload = Vec::new();
    payload.extend_from_slice(format!("HTTP/1.1 {} {}\r\n", response.status, reason).as_bytes());
    for (name, value) in &response.headers {
        payload.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
    }
    payload.extend_from_slice(b"Connection: close\r\n\r\n");
    let head_only = buffer.starts_with(b"HEAD ");
    if !head_only {
        payload.extend_from_slice(&response.body);
    }
    let _ = stream.write_all(&payload);
    let _ = stream.flush();
}

type HttpHeaderList = Vec<(String, String)>;
type ParsedHttpRequest = (String, String, HttpHeaderList);

fn parse_http_request(buffer: &[u8]) -> Option<ParsedHttpRequest> {
    let text = std::str::from_utf8(buffer).ok()?;
    let header_block = text.split("\r\n\r\n").next()?;
    let mut lines = header_block.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let version = parts.next()?;
    if !version.starts_with("HTTP/") || parts.next().is_some() {
        return None;
    }
    let mut headers = Vec::new();
    for line in lines {
        if headers.len() >= MAX_HTTP_HEADER_COUNT {
            return None;
        }
        let (name, value) = line.split_once(':')?;
        if name.trim().is_empty() || name.len() > 64 || value.len() > 1024 {
            return None;
        }
        headers.push((name.trim().to_owned(), value.trim().to_owned()));
    }
    Some((method, target, headers))
}

struct TileSnapshot {
    world: String,
    tile_x: i32,
    tile_z: i32,
    min_block_x: i32,
    min_block_z: i32,
    resolution: usize,
    projection: Projection,
    palette: Palette,
    pixels: Vec<String>,
}

fn block_color_for_palette(block: &BlockState, palette: Palette) -> String {
    let material = block.material.to_string();
    let name = material
        .split_once(':')
        .map_or(material.as_str(), |(_, path)| path);
    let known = match name {
        "grass_block" | "moss_block" => Some((0x5a, 0x9e, 0x4b)),
        "stone" | "cobblestone" | "andesite" => Some((0x88, 0x88, 0x88)),
        "deepslate" => Some((0x4b, 0x4b, 0x4b)),
        "dirt" | "coarse_dirt" | "podzol" => Some((0x79, 0x55, 0x3a)),
        "sand" | "sandstone" => Some((0xd9, 0xcf, 0x8f)),
        "water" => Some((0x3b, 0x6f, 0xb6)),
        "lava" => Some((0xd9, 0x5b, 0x1e)),
        "ice" | "packed_ice" | "blue_ice" => Some((0x9b, 0xd3, 0xf5)),
        "snow_block" | "snow" => Some((0xf2, 0xf7, 0xfb)),
        "oak_log" | "spruce_log" | "birch_log" => Some((0x8b, 0x6a, 0x43)),
        "oak_leaves" | "spruce_leaves" | "birch_leaves" => Some((0x3d, 0x7a, 0x32)),
        "netherrack" => Some((0x7a, 0x35, 0x35)),
        "end_stone" => Some((0xd8, 0xd9, 0xa3)),
        _ => None,
    };
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in material.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let (mut r, mut g, mut b) = known.unwrap_or((
        64 + ((hash >> 16) & 0x7f) as u8,
        64 + ((hash >> 8) & 0x7f) as u8,
        64 + (hash & 0x7f) as u8,
    ));
    if palette == Palette::Isometric {
        let shade = 86u16 + ((hash >> 24) & 0x1f) as u16;
        r = ((u16::from(r) * shade) / 100).min(255) as u8;
        g = ((u16::from(g) * shade) / 100).min(255) as u8;
        b = ((u16::from(b) * shade) / 100).min(255) as u8;
    }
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
        "palette": snapshot.palette.as_str(),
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

fn zoom_tile_view(
    world: &str,
    zoom: u8,
    tile_x: i32,
    tile_z: i32,
    record: &TileRecord,
) -> ZoomTileView {
    let span = TILE_BLOCKS << (BASE_ZOOM_LEVEL - zoom.min(BASE_ZOOM_LEVEL));
    let min_block_x = tile_x.saturating_mul(span);
    let min_block_z = tile_z.saturating_mul(span);
    ZoomTileView {
        world: world.to_owned(),
        zoom,
        tile_x,
        tile_z,
        span_blocks: span,
        min_block_x,
        min_block_z,
        max_block_x: min_block_x.saturating_add(span - 1),
        max_block_z: min_block_z.saturating_add(span - 1),
        version: record.version,
        dirty: record.dirty,
    }
}

fn recompute_zoom_dirty(state: &mut WebmapState) {
    for index in state.worlds.values_mut() {
        for record in index.zoom_tiles.values_mut() {
            record.dirty = false;
        }
    }
    let dirty: Vec<DirtyTile> = state.dirty.iter().cloned().collect();
    for tile in dirty {
        let Some(index) = state.worlds.get_mut(&tile.world) else {
            continue;
        };
        let mut zoom_x = tile.tile_x;
        let mut zoom_z = tile.tile_z;
        for level in (0..BASE_ZOOM_LEVEL).rev() {
            zoom_x = zoom_x.div_euclid(2);
            zoom_z = zoom_z.div_euclid(2);
            if let Some(record) = index.zoom_tiles.get_mut(&(level, zoom_x, zoom_z)) {
                record.dirty = true;
            }
        }
    }
}

fn read_dirty_journal_entries(dir: &Path) -> Result<Vec<DirtyJournalEntry>, String> {
    let path = confined_read_path(dir, Path::new(DIRTY_JOURNAL_FILE))
        .map_err(|err| format!("resolve dirty journal: {err}"))?;
    let metadata = match std::fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.to_string()),
    };
    if !metadata.is_file() || metadata.len() > MAX_DIRTY_JOURNAL_BYTES as u64 {
        return Err("dirty journal exceeds configured byte cap".to_owned());
    }
    let raw = std::fs::read_to_string(&path).map_err(|err| err.to_string())?;
    let mut entries = Vec::new();
    for line in raw.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if entries.len() >= MAX_DIRTY_JOURNAL_ENTRIES {
            return Err("dirty journal entry cap exceeded".to_owned());
        }
        let Ok(entry) = serde_json::from_str::<DirtyJournalEntry>(line) else {
            // A torn final line is expected after a crash; stop at the first corrupt record.
            break;
        };
        if !valid_text(&entry.world, MAX_WORLD_NAME)
            || entry.tile_x.abs() > MAX_TILE_COORD
            || entry.tile_z.abs() > MAX_TILE_COORD
        {
            return Err("invalid dirty journal entry".to_owned());
        }
        entries.push(entry);
    }
    Ok(entries)
}

fn append_dirty_journal(dir: &Path, entries: &[DirtyJournalEntry]) -> Result<(), String> {
    let path = confined_write_path(dir, Path::new(DIRTY_JOURNAL_FILE))
        .map_err(|err| format!("resolve dirty journal: {err}"))?;
    let metadata = match std::fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return write_fresh_journal(&path, entries);
        }
        Err(err) => return Err(err.to_string()),
    };
    if !metadata.is_file() || metadata.len() > MAX_DIRTY_JOURNAL_BYTES as u64 {
        return Err("dirty journal exceeds configured byte cap".to_owned());
    }
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .map_err(|err| err.to_string())?;
    let mut payload = Vec::new();
    for entry in entries {
        let line = serde_json::to_vec(entry).map_err(|err| err.to_string())?;
        payload.extend_from_slice(&line);
        payload.push(b'\n');
    }
    file.write_all(&payload).map_err(|err| err.to_string())?;
    file.sync_data().map_err(|err| err.to_string())?;
    Ok(())
}

fn write_fresh_journal(path: &Path, entries: &[DirtyJournalEntry]) -> Result<(), String> {
    let mut payload = Vec::new();
    for entry in entries {
        let line = serde_json::to_vec(entry).map_err(|err| err.to_string())?;
        payload.extend_from_slice(&line);
        payload.push(b'\n');
    }
    atomic_write(path, &payload).map_err(|err| err.to_string())?;
    Ok(())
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
    service: &Arc<WebmapService>,
    ctx: &CommandContext<'_>,
    server: &mut dyn ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(sub) = ctx.args.first().map(String::as_str) else {
        let usage = format!(
            "{WEBMAP_PREFIX} Usage: /webmap <status|markers|addmarker|delmarker|players|live|zoom|dirty|flush|export|exporttile|reload>"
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
        "live" => {
            let markers = match ctx.args.get(1).map(String::as_str) {
                Some(source) => match LiveMarkerKind::from_name(source) {
                    Some(kind) => service
                        .live_markers()
                        .into_iter()
                        .filter(|marker| marker.source == kind)
                        .collect(),
                    None => {
                        let message =
                            format!("{WEBMAP_PREFIX} Unknown live marker source '{source}'.");
                        sink.send_message(&message);
                        return CommandResult::Error(message);
                    }
                },
                None => service.live_markers(),
            };
            let message = if markers.is_empty() {
                format!("{WEBMAP_PREFIX} No live markers.")
            } else {
                let lines: Vec<String> = markers
                    .iter()
                    .take(50)
                    .map(|marker| {
                        format!(
                            "{}:{} @ {} ({:.1}, {:.1}, {:.1})",
                            marker.source.as_str(),
                            marker.id,
                            marker.world,
                            marker.x,
                            marker.y,
                            marker.z
                        )
                    })
                    .collect();
                format!("{WEBMAP_PREFIX} Live markers: {}", lines.join(", "))
            };
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "zoom" => {
            let Some(world) = ctx.args.get(1) else {
                let usage = format!("{WEBMAP_PREFIX} Usage: /webmap zoom <world> [zoom]");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let zoom = match ctx.args.get(2) {
                Some(raw) => match raw.parse::<u8>() {
                    Ok(value) if value <= MAX_ZOOM_LEVEL => Some(value),
                    _ => {
                        let message = format!(
                            "{WEBMAP_PREFIX} Zoom level must be between 0 and {MAX_ZOOM_LEVEL}."
                        );
                        sink.send_message(&message);
                        return CommandResult::Error(message);
                    }
                },
                None => None,
            };
            let tiles = match zoom {
                Some(level) => service.zoom_tiles(world, level),
                None => service.zoom_pyramid(world),
            };
            let message = format!(
                "{WEBMAP_PREFIX} Zoom tiles for {}: {} tile(s).",
                world,
                tiles.len()
            );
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
                    let http_status = if config.http_enabled {
                        match WebmapService::start_http(service) {
                            Ok(addr) => format!("listening on {addr}"),
                            Err(err) => format!("failed ({err})"),
                        }
                    } else {
                        service.stop_http();
                        "disabled".to_owned()
                    };
                    let message = format!(
                        "{WEBMAP_PREFIX} Reloaded {CONFIG_PATH} (export_enabled={}, resolution={}, max_tile_bytes={}, max_exports_per_minute={}, http={})",
                        config.export_enabled,
                        config.tile_resolution,
                        config.max_tile_bytes,
                        config.max_exports_per_minute,
                        http_status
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
        if self.service.config().http_enabled {
            match WebmapService::start_http(&self.service) {
                Ok(addr) => ctx
                    .logger()
                    .info(PLUGIN_NAME, &format!("http api listening on {addr}")),
                Err(err) => ctx
                    .logger()
                    .warn(PLUGIN_NAME, &format!("failed to start http api: {err}")),
            }
        }
        let service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("webmap")
                .alias("map")
                .description("Manage web map tiles, markers and player pins")
                .usage("/webmap <status|markers|addmarker|delmarker|players|live|zoom|dirty|flush|export|exporttile|reload>")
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
                .subcommand(CommandSpec::new("live").permission(ADMIN_PERMISSION).arg(ArgSpec::optional("source")))
                .subcommand(
                    CommandSpec::new("zoom").permission(ADMIN_PERMISSION)
                        .arg(ArgSpec::required("world"))
                        .arg(ArgSpec::optional("zoom")),
                )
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
        self.service.stop_http();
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
            ..WebmapConfig::default()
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
            ..WebmapConfig::default()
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
            ..WebmapConfig::default()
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
            http_rate_limit_per_minute: 0,
            http_max_response_bytes: 1,
            ..WebmapConfig::default()
        };
        let normalized = config.clone().normalized();
        assert_eq!(normalized.tile_resolution, 8);
        assert_eq!(normalized.max_tile_bytes, MAX_TILE_BYTES_LIMIT);
        assert_eq!(normalized.max_exports_per_minute, 1);
        assert_eq!(normalized.http_rate_limit_per_minute, 1);
        assert_eq!(normalized.http_max_response_bytes, 1_024);
        assert!(normalized.validate_bind());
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

    #[test]
    fn zoom_pyramid_levels_propagate_and_flush() {
        let service = WebmapService::new();
        ok(service.register_world("world", "minecraft:overworld", Projection::Isometric));
        let view = ok(service.mark_tile_dirty(
            "world",
            512,
            1023,
            "minecraft:overworld",
            Projection::Isometric,
        ));
        assert_eq!((view.tile_x, view.tile_z), (2, 3));
        let base = ok(service.zoom_tile("world", 4, 2, 3).ok_or("base zoom tile"));
        assert_eq!(base.span_blocks, TILE_BLOCKS);
        assert!(base.dirty);
        let z3 = ok(service.zoom_tile("world", 3, 1, 1).ok_or("z3"));
        assert_eq!(z3.span_blocks, TILE_BLOCKS * 2);
        assert_eq!((z3.min_block_x, z3.min_block_z), (512, 512));
        assert!(z3.dirty);
        let z0 = ok(service.zoom_tile("world", 0, 0, 0).ok_or("z0"));
        assert_eq!(z0.span_blocks, TILE_BLOCKS * 16);
        assert!(z0.dirty);
        assert_eq!(service.zoom_pyramid("world").len(), 5);
        assert!(service.zoom_tile("world", 5, 0, 0).is_none());
        let _ = service.flush_dirty();
        assert!(!ok(service.zoom_tile("world", 4, 2, 3).ok_or("base")).dirty);
        assert!(!ok(service.zoom_tile("world", 3, 1, 1).ok_or("z3")).dirty);
        assert!(!ok(service.zoom_tile("world", 0, 0, 0).ok_or("z0")).dirty);
    }

    #[test]
    fn dirty_journal_flush_is_off_tick_and_replayed_on_restart() {
        let dir = temp_dir("journal");
        let service = WebmapService::new();
        service.set_data_dir(dir.clone());
        ok(service.register_world("world", "minecraft:overworld", Projection::Flat));
        ok(service.mark_tile_dirty("world", 0, 0, "minecraft:overworld", Projection::Flat));
        let job = ok(service.flush_dirty_off_tick(1_000));
        assert_eq!(job.flushed().len(), 1);
        assert_eq!(ok(job.join()), 1);
        service.persist_state().expect("persist");
        let journal = std::fs::read_to_string(dir.join(DIRTY_JOURNAL_FILE)).expect("journal");
        assert!(journal.contains("\"world\""));
        let restarted = WebmapService::new();
        restarted.set_data_dir(dir.clone());
        assert!(ok(restarted.load_state()));
        assert_eq!(restarted.dirty_tiles().len(), 1);
        assert!(ok(restarted.zoom_tile("world", 3, 0, 0).ok_or("z3")).dirty);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn live_markers_cover_external_sources_and_visible_players() {
        let service = WebmapService::new();
        let count = ok(service.set_live_markers(
            LiveMarkerKind::WorldGuard,
            vec![LiveMarkerInput {
                id: "spawn_region".to_owned(),
                world: "world".to_owned(),
                x: 1.0,
                y: 64.0,
                z: 2.0,
                label: "Spawn region".to_owned(),
            }],
        ));
        assert_eq!(count, 1);
        let upserted = ok(service.upsert_live_marker(
            LiveMarkerKind::Warps,
            LiveMarkerInput {
                id: "shop".to_owned(),
                world: "world".to_owned(),
                x: 3.0,
                y: 65.0,
                z: 4.0,
                label: "Shop".to_owned(),
            },
        ));
        assert_eq!(upserted.source, LiveMarkerKind::Warps);
        ok(service.update_player(player(1), "Steve", "world", 1.0, 64.0, 1.0, 0.0));
        ok(service.update_player(player(2), "Hidden", "world", 2.0, 64.0, 2.0, 0.0));
        ok(service.set_player_vanish(player(2), true));
        let live = service.live_markers();
        assert_eq!(live.len(), 3);
        assert!(
            live.iter()
                .any(|marker| marker.source == LiveMarkerKind::Players && marker.label == "Steve")
        );
        assert!(!live.iter().any(|marker| marker.label == "Hidden"));
        assert_eq!(service.live_markers_in_world("world").len(), 3);
        assert_eq!(
            service.set_live_markers(LiveMarkerKind::Players, vec![]),
            Err(WebmapError::InvalidKind)
        );
        service.clear_live_markers(LiveMarkerKind::WorldGuard);
        assert_eq!(service.live_markers().len(), 2);
        assert_eq!(
            LiveMarkerKind::from_name("homes"),
            Some(LiveMarkerKind::Homes)
        );
        assert_eq!(LiveMarkerKind::from_name("bogus"), None);
    }

    #[test]
    fn palette_supports_top_down_and_isometric_shading() {
        use sunrise_plugin_sdk::item::MaterialId;
        let stone = BlockState::new(MaterialId::vanilla("stone"));
        let top = block_color_for_palette(&stone, Palette::TopDown);
        let iso = block_color_for_palette(&stone, Palette::Isometric);
        assert_eq!(top, "#888888");
        assert_ne!(top, iso);
        assert_eq!(Palette::from_projection(Projection::Flat), Palette::TopDown);
        assert_eq!(
            Palette::from_projection(Projection::Isometric),
            Palette::Isometric
        );
        assert_eq!(Palette::from_name("iso"), Some(Palette::Isometric));
        assert_eq!(Palette::from_name("bogus"), None);
    }

    #[test]
    fn http_api_is_bounded_read_only_authenticated_and_confined() {
        let dir = temp_dir("http");
        let tile_path = dir.join(tile_relative_path("world", 0, 0));
        std::fs::create_dir_all(tile_path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&tile_path, b"{\"tile\":true}").expect("tile file");

        let service = Arc::new(WebmapService::new());
        service.set_data_dir(dir.clone());
        service.replace_config(WebmapConfig {
            http_auth_token: "top-secret".to_owned(),
            http_rate_limit_per_minute: 100,
            http_max_response_bytes: 4_096,
            ..WebmapConfig::default()
        });
        ok(service.register_world("world", "minecraft:overworld", Projection::Isometric));
        ok(service.mark_tile_dirty("world", 0, 0, "minecraft:overworld", Projection::Isometric));
        ok(service.add_marker("spawn", MarkerKind::Spawn, "world", 0.0, 64.0, 0.0, "Spawn"));
        ok(service.update_player(player(1), "Steve", "world", 0.0, 64.0, 0.0, 0.0));

        let unauthorized = service.handle_http_request("GET", "/api/v1/status", &[], 1_000);
        assert_eq!(unauthorized.status, 401);
        assert_eq!(
            unauthorized.header("Access-Control-Allow-Origin"),
            Some("*")
        );
        assert!(unauthorized.body_text().contains("unauthorized"));

        let auth = vec![("Authorization".to_owned(), "Bearer top-secret".to_owned())];
        let status = service.handle_http_request("GET", "/api/v1/status", &auth, 1_001);
        assert_eq!(status.status, 200);
        assert!(status.body_text().contains(PLUGIN_NAME));

        let markers = service.handle_http_request("GET", "/api/v1/markers", &auth, 1_002);
        assert_eq!(markers.status, 200);
        assert!(markers.body_text().contains("spawn"));
        let players = service.handle_http_request("GET", "/api/v1/players", &auth, 1_003);
        assert_eq!(players.status, 200);
        assert!(players.body_text().contains("Steve"));
        let tile_meta =
            service.handle_http_request("GET", "/api/v1/worlds/world/tiles/4/0/0", &auth, 1_004);
        assert_eq!(tile_meta.status, 200);
        assert!(tile_meta.body_text().contains("span_blocks"));
        let tile_file = service.handle_http_request("GET", "/api/v1/tiles/world/0/0", &auth, 1_005);
        assert_eq!(tile_file.status, 200);
        assert_eq!(tile_file.body, b"{\"tile\":true}");
        let missing = service.handle_http_request("GET", "/api/v1/tiles/world/1/1", &auth, 1_006);
        assert_eq!(missing.status, 404);

        let traversal = service.handle_http_request("GET", "/api/v1/../etc/passwd", &auth, 1_007);
        assert_eq!(traversal.status, 400);
        let encoded = service.handle_http_request("GET", "/api/v1/%2e%2e/secret", &auth, 1_008);
        assert_eq!(encoded.status, 400);
        let post = service.handle_http_request("POST", "/api/v1/status", &auth, 1_009);
        assert_eq!(post.status, 405);
        assert_eq!(post.header("Allow"), Some("GET, HEAD, OPTIONS"));
        let options = service.handle_http_request("OPTIONS", "/api/v1/status", &[], 1_010);
        assert_eq!(options.status, 204);

        // Query auth works and does not leak through CORS preflight.
        let query_auth =
            service.handle_http_request("GET", "/healthz?token=top-secret", &[], 1_011);
        assert_eq!(query_auth.status, 200);

        // Response cap converts oversized payloads into a bounded 413.
        for index in 0..80 {
            ok(service.add_marker(
                &format!("bulk_{index}"),
                MarkerKind::Custom,
                "world",
                f64::from(index),
                64.0,
                0.0,
                "Bulk marker to exercise response bounds",
            ));
        }
        service.replace_config(WebmapConfig {
            http_auth_token: String::new(),
            http_rate_limit_per_minute: 100,
            http_max_response_bytes: 1_024,
            ..WebmapConfig::default()
        });
        let oversized = service.handle_http_request("GET", "/api/v1/markers", &[], 1_012);
        assert_eq!(oversized.status, 413);
        assert!(oversized.body.len() < 1_024);

        // Rate limit rejects requests over the configured minute budget.
        let limited = Arc::new(WebmapService::new());
        limited.replace_config(WebmapConfig {
            http_rate_limit_per_minute: 1,
            ..WebmapConfig::default()
        });
        let first = limited.handle_http_request("GET", "/healthz", &[], 2_000);
        assert_eq!(first.status, 200);
        let second = limited.handle_http_request("GET", "/healthz", &[], 2_001);
        assert_eq!(second.status, 429);
        assert_eq!(second.header("Retry-After"), Some("60"));

        // Real background listener serves requests and stops on disable.
        let live = Arc::new(WebmapService::new());
        live.replace_config(WebmapConfig {
            http_enabled: true,
            ..WebmapConfig::default()
        });
        let addr = ok(WebmapService::start_http_on(&live, "127.0.0.1:0"));
        assert_eq!(live.http_addr(), Some(addr));
        let mut stream = std::net::TcpStream::connect(addr).expect("connect");
        use std::io::{Read, Write};
        stream
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .expect("write");
        let mut response = String::new();
        stream.read_to_string(&mut response).expect("read");
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains("\"status\":\"ok\""));
        live.stop_http();
        assert_eq!(live.http_addr(), None);
        assert_eq!(live.panel_snapshot().http_requests, 1);
        let _ = std::fs::remove_dir_all(dir);
    }
}
