#![forbid(unsafe_code)]
//! `sunrise-webmap`: per-world tile index, markers, player pins and panel export.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::brigadier::ArgumentType;
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::error::SdkResult;
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext, ServerContext};

pub const PLUGIN_NAME: &str = "sunrise-webmap";
pub const WEBMAP_PREFIX: &str = "[Webmap]";
pub const ADMIN_PERMISSION: &str = "sunrise.webmap.admin";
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

#[derive(Default)]
struct WebmapState {
    worlds: BTreeMap<String, WorldIndex>,
    dirty: BTreeSet<DirtyTile>,
    markers: BTreeMap<String, MarkerRecord>,
    players: BTreeMap<PlayerId, PlayerPin>,
    total_tile_marks: u64,
    total_dirty_flushes: u64,
    revision: u64,
}

#[derive(Default)]
pub struct WebmapService {
    state: Mutex<WebmapState>,
}

impl WebmapService {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, WebmapState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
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
        Ok(TileView {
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
        Ok(view)
    }

    #[must_use]
    pub fn remove_marker(&self, name: &str) -> bool {
        let mut state = self.lock();
        let removed = state.markers.remove(name).is_some();
        if removed {
            state.revision = state.revision.saturating_add(1);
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
            "{WEBMAP_PREFIX} Usage: /webmap <status|markers|addmarker|delmarker|players|dirty|flush|export>"
        );
        sink.send_message(&usage);
        return CommandResult::Usage(usage);
    };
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
        let service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("webmap")
                .alias("map")
                .permission(ADMIN_PERMISSION)
                .description("Manage web map tiles, markers and player pins")
                .usage("/webmap <status|markers|addmarker|delmarker|players|dirty|flush|export>")
                .subcommand(CommandSpec::new("status"))
                .subcommand(CommandSpec::new("markers"))
                .subcommand(
                    CommandSpec::new("addmarker")
                        .arg(ArgSpec::required("name"))
                        .arg(ArgSpec::required("kind"))
                        .arg(ArgSpec::required("world"))
                        .arg(ArgSpec::required("x"))
                        .arg(ArgSpec::required("y"))
                        .arg(ArgSpec::required("z"))
                        .arg(ArgSpec::required("label").with_type(ArgumentType::GreedyString)),
                )
                .subcommand(CommandSpec::new("delmarker").arg(ArgSpec::required("name")))
                .subcommand(CommandSpec::new("players"))
                .subcommand(CommandSpec::new("dirty"))
                .subcommand(CommandSpec::new("flush"))
                .subcommand(CommandSpec::new("export")),
            Box::new(move |command_ctx, server, sink| {
                handle_webmap_command(&service, command_ctx, server, sink)
            }),
        )?;
        ctx.register_service(Arc::clone(&self.service))?;
        ctx.logger().info(PLUGIN_NAME, "enabled");
        Ok(())
    }

    fn on_disable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        ctx.logger().info(PLUGIN_NAME, "disabled");
        Ok(())
    }
}

#[cfg(test)]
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

        let mut host = LiveServerHost::new();
        let mut manager = PluginManager::new();
        assert!(
            manager
                .register(Box::new(SunriseWebmapPlugin::new()))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
    }
}
