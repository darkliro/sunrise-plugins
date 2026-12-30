#![forbid(unsafe_code)]
//! `sunrise-npcs`: interactive NPCs with skin and pose metadata, dialogue and click commands.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::brigadier::ArgumentType;
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::config::{ConfigStore, ScopedConfigStore};
use sunrise_plugin_sdk::custom_entity::{CustomEntityHandle, CustomEntityHost, CustomEntityOwner};
use sunrise_plugin_sdk::error::{SdkError, SdkResult};
use sunrise_plugin_sdk::event::EventPriority;
use sunrise_plugin_sdk::events::player::{PlayerInteractEntityEvent, PlayerJoinEvent};
use sunrise_plugin_sdk::identity::{PlayerId, WorldId};
use sunrise_plugin_sdk::nbt::{NbtCompound, NbtValue};
use sunrise_plugin_sdk::pdc::NamespacedKey;
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext, ServerContext};
use sunrise_plugin_sdk::spatial::Location;

mod storage;
use crate::storage::{atomic_write, confined_read_path, confined_write_path};

pub const PLUGIN_NAME: &str = "sunrise-npcs";
pub const NPC_PREFIX: &str = "[NPC]";
pub const ADMIN_PERMISSION: &str = "sunrise.npcs.admin";
pub const USE_PERMISSION: &str = "sunrise.npcs.use";
pub const CONFIG_PATH: &str = "npcs.toml";
pub const STATE_FILE: &str = "npcs-state.json";
const STATE_VERSION: u32 = 1;
const NPC_PDC_KEY: NamespacedKey = NamespacedKey::from_static("sunrise", "npc_id");
pub const DEFAULT_CLICK_COOLDOWN_MS: u64 = 1_000;
pub const MAX_NPCS: usize = 256;
pub const MAX_DIALOGUE_LINES: usize = 20;
pub const MAX_COMMANDS: usize = 10;
pub const MAX_LINE_LEN: usize = 128;
pub const MAX_DIALOGUE_BYTES: usize = 2048;
pub const MAX_TEXTURE_LEN: usize = 256;
pub const MAX_COORD: f64 = 30_000_000.0;

fn current_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NpcConfig {
    pub allowed_commands: Vec<String>,
    pub click_cooldown_ms: u64,
    pub skin_sync_on_join: bool,
}

impl Default for NpcConfig {
    fn default() -> Self {
        Self {
            allowed_commands: vec![
                "say".to_owned(),
                "me".to_owned(),
                "msg".to_owned(),
                "tell".to_owned(),
                "spawn".to_owned(),
                "warp".to_owned(),
                "menu".to_owned(),
                "help".to_owned(),
            ],
            click_cooldown_ms: DEFAULT_CLICK_COOLDOWN_MS,
            skin_sync_on_join: true,
        }
    }
}

impl NpcConfig {
    #[must_use]
    pub fn normalized(mut self) -> Self {
        let defaults = NpcConfig::default();
        self.allowed_commands = self
            .allowed_commands
            .into_iter()
            .map(|command| command.trim().to_ascii_lowercase())
            .filter(|command| {
                !command.is_empty()
                    && command.len() <= 32
                    && command
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
            })
            .take(64)
            .collect();
        if self.allowed_commands.is_empty() {
            self.allowed_commands = defaults.allowed_commands;
        }
        self.allowed_commands.sort();
        self.allowed_commands.dedup();
        self.click_cooldown_ms = self.click_cooldown_ms.clamp(0, 300_000);
        self
    }
}

pub fn load_config(store: &dyn ConfigStore) -> SdkResult<NpcConfig> {
    match store.load_raw(CONFIG_PATH)? {
        Some(raw) => toml::from_str::<NpcConfig>(&raw)
            .map(NpcConfig::normalized)
            .map_err(|err| SdkError::ConfigError(format!("invalid {CONFIG_PATH}: {err}"))),
        None => Ok(NpcConfig::default().normalized()),
    }
}

pub fn save_config(store: &dyn ConfigStore, config: &NpcConfig) -> SdkResult<()> {
    let normalized = config.clone().normalized();
    let raw = toml::to_string(&normalized)
        .map_err(|err| SdkError::ConfigError(format!("failed to render {CONFIG_PATH}: {err}")))?;
    store.save_raw(CONFIG_PATH, &raw)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Pose {
    #[default]
    Standing,
    Sitting,
    Sneaking,
    Swimming,
    Flying,
    Sleeping,
    Pointing,
    Crawling,
}

impl Pose {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standing => "standing",
            Self::Sitting => "sitting",
            Self::Sneaking => "sneaking",
            Self::Swimming => "swimming",
            Self::Flying => "flying",
            Self::Sleeping => "sleeping",
            Self::Pointing => "pointing",
            Self::Crawling => "crawling",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "standing" | "stand" => Some(Self::Standing),
            "sitting" | "sit" => Some(Self::Sitting),
            "sneaking" | "sneak" => Some(Self::Sneaking),
            "swimming" | "swim" => Some(Self::Swimming),
            "flying" | "fly" => Some(Self::Flying),
            "sleeping" | "sleep" => Some(Self::Sleeping),
            "pointing" | "point" => Some(Self::Pointing),
            "crawling" | "crawl" => Some(Self::Crawling),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkinModel {
    #[default]
    Classic,
    Slim,
}

impl SkinModel {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Classic => "classic",
            Self::Slim => "slim",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "classic" | "steve" | "wide" => Some(Self::Classic),
            "slim" | "alex" => Some(Self::Slim),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkinMeta {
    pub texture: String,
    pub model: SkinModel,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NpcError {
    InvalidId,
    InvalidEntityType,
    InvalidDisplayName,
    InvalidWorld,
    InvalidCoords,
    InvalidRotation,
    InvalidPose,
    InvalidSkin,
    InvalidDialogue,
    InvalidCommand,
    AlreadyExists,
    NotFound,
    TooManyNpcs,
    TooManyCommands,
    CooldownActive,
}

impl fmt::Display for NpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidId => f.write_str("NPC id must be 1-32 letters, digits, '_', '-' or '.'"),
            Self::InvalidEntityType => {
                f.write_str("entity type must be 1-32 letters, digits or '_'")
            }
            Self::InvalidDisplayName => {
                f.write_str("display name must be 1-48 printable characters")
            }
            Self::InvalidWorld => f.write_str("world name must be 1-64 characters"),
            Self::InvalidCoords => f.write_str("coordinates must be finite numbers within range"),
            Self::InvalidRotation => f.write_str("yaw and pitch must be finite numbers"),
            Self::InvalidPose => f.write_str("unknown NPC pose"),
            Self::InvalidSkin => f.write_str("skin texture must be 1-256 printable characters"),
            Self::InvalidDialogue => {
                f.write_str("dialogue must be 1-20 lines of 1-128 printable characters")
            }
            Self::InvalidCommand => {
                f.write_str("command must be 1-128 printable characters without control codes")
            }
            Self::AlreadyExists => f.write_str("an NPC with that id already exists"),
            Self::NotFound => f.write_str("NPC was not found"),
            Self::TooManyNpcs => f.write_str("NPC limit reached"),
            Self::TooManyCommands => f.write_str("click-command limit reached"),
            Self::CooldownActive => f.write_str("NPC click is on cooldown"),
        }
    }
}

impl std::error::Error for NpcError {}

fn valid_id(id: &str) -> bool {
    let trimmed = id.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 32
        && trimmed.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-' || byte == b'.'
        })
}

fn valid_entity_type(entity_type: &str) -> bool {
    let trimmed = entity_type.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 32
        && trimmed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b':')
}

fn valid_world(world: &str) -> bool {
    let trimmed = world.trim();
    !trimmed.is_empty() && trimmed.len() <= 64 && !trimmed.chars().any(char::is_control)
}

fn valid_display_name(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty() && trimmed.chars().count() <= 48 && !trimmed.chars().any(char::is_control)
}

fn valid_coords(x: f64, y: f64, z: f64) -> bool {
    [x, y, z]
        .into_iter()
        .all(|value| value.is_finite() && value.abs() <= MAX_COORD)
}

fn valid_rotation(yaw: f32, pitch: f32) -> bool {
    yaw.is_finite() && pitch.is_finite() && yaw.abs() <= 360_000.0 && pitch.abs() <= 360_000.0
}

fn valid_line(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty()
        && trimmed.chars().count() <= MAX_LINE_LEN
        && !trimmed.chars().any(char::is_control)
}

fn valid_dialogue(lines: &[String]) -> bool {
    if lines.is_empty() || lines.len() > MAX_DIALOGUE_LINES {
        return false;
    }
    if lines.iter().any(|line| !valid_line(line)) {
        return false;
    }
    lines.iter().map(|line| line.trim().len()).sum::<usize>() <= MAX_DIALOGUE_BYTES
}

fn valid_command(command: &str) -> bool {
    let trimmed = command.trim();
    !trimmed.is_empty()
        && trimmed.chars().count() <= MAX_LINE_LEN
        && !trimmed.chars().any(char::is_control)
}

fn valid_texture(texture: &str) -> bool {
    let trimmed = texture.trim();
    !trimmed.is_empty()
        && trimmed.len() <= MAX_TEXTURE_LEN
        && !trimmed.chars().any(char::is_control)
        && !trimmed.chars().any(char::is_whitespace)
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct NpcView {
    pub id: String,
    pub entity_type: String,
    pub display_name: String,
    pub world: String,
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub yaw: f32,
    pub pitch: f32,
    pub skin: Option<SkinMeta>,
    pub pose: Pose,
    pub dialogue: Vec<String>,
    pub commands: Vec<String>,
    pub visible: bool,
    pub interactions: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct InteractionOutcome {
    pub npc_id: String,
    pub player_name: String,
    pub dialogue: Vec<String>,
    pub commands: Vec<String>,
    pub interaction_count: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ClickOutcome {
    pub npc_id: String,
    pub dialogue: Vec<String>,
    pub commands: Vec<String>,
    pub blocked_commands: Vec<String>,
    pub interaction_count: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedNpc {
    id: String,
    entity_type: String,
    display_name: String,
    world: String,
    x: f64,
    y: f64,
    z: f64,
    yaw: f32,
    pitch: f32,
    skin: Option<SkinMeta>,
    pose: Pose,
    dialogue: Vec<String>,
    commands: Vec<String>,
    visible: bool,
    interactions: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    npcs: Vec<PersistedNpc>,
    #[serde(default)]
    total_created: u64,
    #[serde(default)]
    total_removed: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NpcPanelSnapshot {
    pub plugin: String,
    pub npcs: usize,
    pub visible: usize,
    pub with_skin: usize,
    pub dialogue_lines: usize,
    pub commands: usize,
    pub interactions: u64,
    pub host_handles: usize,
    pub total_created: u64,
    pub total_removed: u64,
    pub revision: u64,
}

#[derive(Clone, Debug, PartialEq)]
struct NpcRecord {
    id: String,
    entity_type: String,
    display_name: String,
    world: String,
    x: u64,
    y: u64,
    z: u64,
    yaw: u32,
    pitch: u32,
    skin: Option<SkinMeta>,
    pose: Pose,
    dialogue: Vec<String>,
    commands: Vec<String>,
    visible: bool,
    interactions: u64,
}

impl NpcRecord {
    fn x(&self) -> f64 {
        f64::from_bits(self.x)
    }

    fn y(&self) -> f64 {
        f64::from_bits(self.y)
    }

    fn z(&self) -> f64 {
        f64::from_bits(self.z)
    }

    fn yaw(&self) -> f32 {
        f32::from_bits(self.yaw)
    }

    fn pitch(&self) -> f32 {
        f32::from_bits(self.pitch)
    }

    fn view(&self) -> NpcView {
        NpcView {
            id: self.id.clone(),
            entity_type: self.entity_type.clone(),
            display_name: self.display_name.clone(),
            world: self.world.clone(),
            x: self.x(),
            y: self.y(),
            z: self.z(),
            yaw: self.yaw(),
            pitch: self.pitch(),
            skin: self.skin.clone(),
            pose: self.pose,
            dialogue: self.dialogue.clone(),
            commands: self.commands.clone(),
            visible: self.visible,
            interactions: self.interactions,
        }
    }
}

struct NpcState {
    npcs: BTreeMap<String, NpcRecord>,
    handles: BTreeMap<String, CustomEntityHandle>,
    config: NpcConfig,
    click_cooldowns: BTreeMap<(String, PlayerId), u64>,
    total_created: u64,
    total_removed: u64,
    revision: u64,
}

pub struct NpcService {
    state: Mutex<NpcState>,
    data_dir: Mutex<Option<PathBuf>>,
    write_lock: Arc<Mutex<()>>,
    last_written_revision: Arc<Mutex<u64>>,
}

impl NpcService {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(NpcState {
                npcs: BTreeMap::new(),
                handles: BTreeMap::new(),
                config: NpcConfig::default().normalized(),
                click_cooldowns: BTreeMap::new(),
                total_created: 0,
                total_removed: 0,
                revision: 0,
            }),
            data_dir: Mutex::new(None),
            write_lock: Arc::new(Mutex::new(())),
            last_written_revision: Arc::new(Mutex::new(0)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, NpcState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[must_use]
    pub fn config(&self) -> NpcConfig {
        self.lock().config.clone()
    }

    pub fn replace_config(&self, config: NpcConfig) {
        self.lock().config = config.normalized();
    }

    pub fn reload_config(&self, store: &dyn ConfigStore) -> SdkResult<NpcConfig> {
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
            npcs: state
                .npcs
                .values()
                .map(|npc| PersistedNpc {
                    id: npc.id.clone(),
                    entity_type: npc.entity_type.clone(),
                    display_name: npc.display_name.clone(),
                    world: npc.world.clone(),
                    x: npc.x(),
                    y: npc.y(),
                    z: npc.z(),
                    yaw: npc.yaw(),
                    pitch: npc.pitch(),
                    skin: npc.skin.clone(),
                    pose: npc.pose,
                    dialogue: npc.dialogue.clone(),
                    commands: npc.commands.clone(),
                    visible: npc.visible,
                    interactions: npc.interactions,
                })
                .collect(),
            total_created: state.total_created,
            total_removed: state.total_removed,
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
        if stored.npcs.len() > MAX_NPCS {
            return Err("persisted NPC limit exceeded".to_owned());
        }
        let mut npcs = BTreeMap::new();
        for entry in stored.npcs {
            if !valid_id(&entry.id)
                || !valid_entity_type(&entry.entity_type)
                || !valid_display_name(&entry.display_name)
                || !valid_world(&entry.world)
                || !valid_coords(entry.x, entry.y, entry.z)
                || !valid_rotation(entry.yaw, entry.pitch)
                || !valid_dialogue(&entry.dialogue)
            {
                return Err("invalid persisted NPC".to_owned());
            }
            if entry.commands.len() > MAX_COMMANDS
                || entry.commands.iter().any(|command| !valid_command(command))
            {
                return Err("invalid persisted NPC commands".to_owned());
            }
            if let Some(skin) = &entry.skin
                && !valid_texture(&skin.texture)
            {
                return Err("invalid persisted NPC skin".to_owned());
            }
            let id = entry.id.trim().to_owned();
            if npcs.contains_key(&id) {
                return Err("duplicate persisted NPC".to_owned());
            }
            npcs.insert(
                id.clone(),
                NpcRecord {
                    id,
                    entity_type: entry.entity_type.trim().to_ascii_lowercase(),
                    display_name: entry.display_name.trim().to_owned(),
                    world: entry.world.trim().to_owned(),
                    x: entry.x.to_bits(),
                    y: entry.y.to_bits(),
                    z: entry.z.to_bits(),
                    yaw: entry.yaw.to_bits(),
                    pitch: entry.pitch.to_bits(),
                    skin: entry.skin,
                    pose: entry.pose,
                    dialogue: entry
                        .dialogue
                        .into_iter()
                        .map(|line| line.trim().to_owned())
                        .collect(),
                    commands: entry.commands,
                    visible: entry.visible,
                    interactions: entry.interactions,
                },
            );
        }
        let mut state = self.lock();
        state.npcs = npcs;
        state.handles.clear();
        state.click_cooldowns.clear();
        state.total_created = stored.total_created;
        state.total_removed = stored.total_removed;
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

    #[allow(clippy::too_many_arguments)]
    pub fn create_npc(
        &self,
        id: &str,
        entity_type: &str,
        display_name: &str,
        world: &str,
        x: f64,
        y: f64,
        z: f64,
        yaw: f32,
        pitch: f32,
    ) -> Result<NpcView, NpcError> {
        if !valid_id(id) {
            return Err(NpcError::InvalidId);
        }
        if !valid_entity_type(entity_type) {
            return Err(NpcError::InvalidEntityType);
        }
        if !valid_display_name(display_name) {
            return Err(NpcError::InvalidDisplayName);
        }
        if !valid_world(world) {
            return Err(NpcError::InvalidWorld);
        }
        if !valid_coords(x, y, z) {
            return Err(NpcError::InvalidCoords);
        }
        if !valid_rotation(yaw, pitch) {
            return Err(NpcError::InvalidRotation);
        }
        let id = id.trim().to_owned();
        let mut state = self.lock();
        if state.npcs.contains_key(&id) {
            return Err(NpcError::AlreadyExists);
        }
        if state.npcs.len() >= MAX_NPCS {
            return Err(NpcError::TooManyNpcs);
        }
        let record = NpcRecord {
            id: id.clone(),
            entity_type: entity_type.trim().to_ascii_lowercase(),
            display_name: display_name.trim().to_owned(),
            world: world.trim().to_owned(),
            x: x.to_bits(),
            y: y.to_bits(),
            z: z.to_bits(),
            yaw: yaw.to_bits(),
            pitch: pitch.to_bits(),
            skin: None,
            pose: Pose::default(),
            dialogue: vec!["Hello {player}!".to_owned()],
            commands: Vec::new(),
            visible: true,
            interactions: 0,
        };
        let view = record.view();
        state.npcs.insert(id, record);
        state.total_created = state.total_created.saturating_add(1);
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    pub fn remove_npc(&self, id: &str) -> bool {
        let mut state = self.lock();
        let removed = state.npcs.remove(id).is_some();
        state.handles.remove(id);
        state.click_cooldowns.retain(|(npc_id, _), _| npc_id != id);
        if removed {
            state.total_removed = state.total_removed.saturating_add(1);
            state.revision = state.revision.saturating_add(1);
        }
        drop(state);
        if removed {
            self.persist_state_async();
        }
        removed
    }

    #[must_use]
    pub fn get_npc(&self, id: &str) -> Option<NpcView> {
        self.lock().npcs.get(id).map(NpcRecord::view)
    }

    #[must_use]
    pub fn list_npcs(&self) -> Vec<NpcView> {
        self.lock().npcs.values().map(NpcRecord::view).collect()
    }

    pub fn set_skin(&self, id: &str, texture: &str, model: SkinModel) -> Result<NpcView, NpcError> {
        if !valid_texture(texture) {
            return Err(NpcError::InvalidSkin);
        }
        let mut state = self.lock();
        let Some(record) = state.npcs.get_mut(id) else {
            return Err(NpcError::NotFound);
        };
        record.skin = Some(SkinMeta {
            texture: texture.trim().to_owned(),
            model,
        });
        let view = record.view();
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    pub fn clear_skin(&self, id: &str) -> Result<NpcView, NpcError> {
        let mut state = self.lock();
        let Some(record) = state.npcs.get_mut(id) else {
            return Err(NpcError::NotFound);
        };
        record.skin = None;
        let view = record.view();
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    pub fn set_pose(&self, id: &str, pose: Pose) -> Result<NpcView, NpcError> {
        let mut state = self.lock();
        let Some(record) = state.npcs.get_mut(id) else {
            return Err(NpcError::NotFound);
        };
        record.pose = pose;
        let view = record.view();
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    pub fn set_dialogue(&self, id: &str, lines: Vec<String>) -> Result<NpcView, NpcError> {
        if !valid_dialogue(&lines) {
            return Err(NpcError::InvalidDialogue);
        }
        let mut state = self.lock();
        let Some(record) = state.npcs.get_mut(id) else {
            return Err(NpcError::NotFound);
        };
        record.dialogue = lines
            .into_iter()
            .map(|line| line.trim().to_owned())
            .collect();
        let view = record.view();
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    pub fn add_command(&self, id: &str, command: &str) -> Result<NpcView, NpcError> {
        if !valid_command(command) {
            return Err(NpcError::InvalidCommand);
        }
        let mut state = self.lock();
        let Some(record) = state.npcs.get_mut(id) else {
            return Err(NpcError::NotFound);
        };
        if record.commands.len() >= MAX_COMMANDS {
            return Err(NpcError::TooManyCommands);
        }
        let cleaned = command.trim().trim_start_matches('/').to_owned();
        if !valid_command(&cleaned) {
            return Err(NpcError::InvalidCommand);
        }
        record.commands.push(cleaned);
        let view = record.view();
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    pub fn clear_commands(&self, id: &str) -> Result<NpcView, NpcError> {
        let mut state = self.lock();
        let Some(record) = state.npcs.get_mut(id) else {
            return Err(NpcError::NotFound);
        };
        record.commands.clear();
        let view = record.view();
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    pub fn move_npc(
        &self,
        id: &str,
        world: &str,
        x: f64,
        y: f64,
        z: f64,
    ) -> Result<NpcView, NpcError> {
        if !valid_world(world) {
            return Err(NpcError::InvalidWorld);
        }
        if !valid_coords(x, y, z) {
            return Err(NpcError::InvalidCoords);
        }
        let mut state = self.lock();
        let Some(record) = state.npcs.get_mut(id) else {
            return Err(NpcError::NotFound);
        };
        record.world = world.trim().to_owned();
        record.x = x.to_bits();
        record.y = y.to_bits();
        record.z = z.to_bits();
        let view = record.view();
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    pub fn set_visible(&self, id: &str, visible: bool) -> Result<NpcView, NpcError> {
        let mut state = self.lock();
        let Some(record) = state.npcs.get_mut(id) else {
            return Err(NpcError::NotFound);
        };
        record.visible = visible;
        let view = record.view();
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    pub fn interact(
        &self,
        id: &str,
        _player: PlayerId,
        player_name: &str,
    ) -> Result<InteractionOutcome, NpcError> {
        let name = if player_name.trim().is_empty() {
            "Player"
        } else {
            player_name.trim()
        };
        let mut state = self.lock();
        let Some(record) = state.npcs.get_mut(id) else {
            return Err(NpcError::NotFound);
        };
        record.interactions = record.interactions.saturating_add(1);
        let dialogue: Vec<String> = record
            .dialogue
            .iter()
            .map(|line| line.replace("{player}", name))
            .collect();
        let commands: Vec<String> = record
            .commands
            .iter()
            .map(|command| command.replace("{player}", name))
            .collect();
        let outcome = InteractionOutcome {
            npc_id: record.id.clone(),
            player_name: name.to_owned(),
            dialogue,
            commands,
            interaction_count: record.interactions,
        };
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(outcome)
    }

    /// Handles an NPC click: substitutes the sanitized player token, filters commands by
    /// the configured allowlist, enforces per-player cooldowns and records the interaction.
    pub fn click_npc(
        &self,
        id: &str,
        player: PlayerId,
        player_name: &str,
        now_ms: u64,
    ) -> Result<ClickOutcome, NpcError> {
        let raw_name = player_name.trim();
        let display_name = if raw_name.is_empty() {
            "Player"
        } else {
            raw_name
        };
        let token: String = raw_name
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
            .take(16)
            .collect();
        let token = if token.is_empty() {
            "Player".to_owned()
        } else {
            token
        };
        let mut state = self.lock();
        let config = state.config.clone();
        let Some(record) = state.npcs.get(id) else {
            return Err(NpcError::NotFound);
        };
        let cooldown_until = state
            .click_cooldowns
            .get(&(id.to_owned(), player))
            .map(|last| last.saturating_add(config.click_cooldown_ms));
        if cooldown_until.is_some_and(|until| now_ms < until) {
            return Err(NpcError::CooldownActive);
        }
        let dialogue: Vec<String> = record
            .dialogue
            .iter()
            .map(|line| line.replace("{player}", display_name))
            .collect();
        let mut commands = Vec::new();
        let mut blocked_commands = Vec::new();
        for raw_command in &record.commands {
            let command = raw_command.replace("{player}", &token);
            let root = command
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if config.allowed_commands.binary_search(&root).is_ok() {
                commands.push(command);
            } else {
                blocked_commands.push(command);
            }
        }
        let Some(record) = state.npcs.get_mut(id) else {
            return Err(NpcError::NotFound);
        };
        record.interactions = record.interactions.saturating_add(1);
        let interaction_count = record.interactions;
        state
            .click_cooldowns
            .insert((id.to_owned(), player), now_ms);
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(ClickOutcome {
            npc_id: id.to_owned(),
            dialogue,
            commands,
            blocked_commands,
            interaction_count,
        })
    }

    #[must_use]
    pub fn handle(&self, id: &str) -> Option<CustomEntityHandle> {
        self.lock().handles.get(id).copied()
    }

    pub fn set_handle(&self, id: &str, handle: CustomEntityHandle) {
        self.lock().handles.insert(id.to_owned(), handle);
    }

    pub fn take_handle(&self, id: &str) -> Option<CustomEntityHandle> {
        self.lock().handles.remove(id)
    }

    pub fn take_all_handles(&self) -> Vec<CustomEntityHandle> {
        let mut state = self.lock();
        let handles: Vec<CustomEntityHandle> = state.handles.values().copied().collect();
        state.handles.clear();
        handles
    }

    #[must_use]
    pub fn panel_snapshot(&self) -> NpcPanelSnapshot {
        let state = self.lock();
        let mut visible = 0usize;
        let mut with_skin = 0usize;
        let mut dialogue_lines = 0usize;
        let mut commands = 0usize;
        let mut interactions = 0u64;
        for record in state.npcs.values() {
            if record.visible {
                visible += 1;
            }
            if record.skin.is_some() {
                with_skin += 1;
            }
            dialogue_lines += record.dialogue.len();
            commands += record.commands.len();
            interactions = interactions.saturating_add(record.interactions);
        }
        NpcPanelSnapshot {
            plugin: PLUGIN_NAME.to_owned(),
            npcs: state.npcs.len(),
            visible,
            with_skin,
            dialogue_lines,
            commands,
            interactions,
            host_handles: state.handles.len(),
            total_created: state.total_created,
            total_removed: state.total_removed,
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
        let lines: Vec<String> = self
            .lock()
            .npcs
            .values()
            .map(|record| {
                format!(
                    "{} [{}] @ {} ({:.1}, {:.1}, {:.1}) pose={} dialogue={} commands={}",
                    record.id,
                    record.entity_type,
                    record.world,
                    record.x(),
                    record.y(),
                    record.z(),
                    record.pose.as_str(),
                    record.dialogue.len(),
                    record.commands.len()
                )
            })
            .collect();
        PanelDescriptor::new(PLUGIN_NAME, Component::text("Sunrise NPCs"))
            .with_revision(snapshot.revision)
            .with_widgets(vec![
                PanelWidget::metric("npcs", snapshot.npcs as f64),
                PanelWidget::metric("visible", snapshot.visible as f64),
                PanelWidget::metric("with_skin", snapshot.with_skin as f64),
                PanelWidget::metric("dialogue_lines", snapshot.dialogue_lines as f64),
                PanelWidget::metric("commands", snapshot.commands as f64),
                PanelWidget::metric("interactions", snapshot.interactions as f64),
                PanelWidget::log(lines),
            ])
    }
}

impl Default for NpcService {
    fn default() -> Self {
        Self::new()
    }
}

pub fn plugin_meta() -> PluginMeta {
    PluginMeta::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION")).with_api_version(ApiVersion::new(8, 0))
}

pub struct SunriseNpcsPlugin {
    meta: PluginMeta,
    service: Arc<NpcService>,
}

impl SunriseNpcsPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self::with_service(Arc::new(NpcService::new()))
    }

    #[must_use]
    pub fn with_service(service: Arc<NpcService>) -> Self {
        Self {
            meta: plugin_meta(),
            service,
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<NpcService> {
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

impl Default for SunriseNpcsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

fn parse_coord(raw: &str) -> Option<f64> {
    raw.parse::<f64>().ok().filter(|value| value.is_finite())
}

fn build_nbt(view: &NpcView) -> NbtCompound {
    let mut nbt = NbtCompound::new();
    nbt.insert("sunrise_npc_id", NbtValue::String(view.id.clone()));
    nbt.insert("entity_type", NbtValue::String(view.entity_type.clone()));
    nbt.insert("display_name", NbtValue::String(view.display_name.clone()));
    nbt.insert("world", NbtValue::String(view.world.clone()));
    nbt.insert("x", NbtValue::Double(view.x));
    nbt.insert("y", NbtValue::Double(view.y));
    nbt.insert("z", NbtValue::Double(view.z));
    nbt.insert("yaw", NbtValue::Float(view.yaw));
    nbt.insert("pitch", NbtValue::Float(view.pitch));
    nbt.insert("pose", NbtValue::String(view.pose.as_str().to_owned()));
    if let Some(skin) = &view.skin {
        nbt.insert("skin_texture", NbtValue::String(skin.texture.clone()));
        nbt.insert(
            "skin_model",
            NbtValue::String(skin.model.as_str().to_owned()),
        );
    }
    nbt.insert(
        "dialogue",
        NbtValue::List(
            view.dialogue
                .iter()
                .map(|line| NbtValue::String(line.clone()))
                .collect(),
        ),
    );
    nbt.insert(
        "commands",
        NbtValue::List(
            view.commands
                .iter()
                .map(|command| NbtValue::String(command.clone()))
                .collect(),
        ),
    );
    nbt
}

fn sync_with_host(
    service: &NpcService,
    host: &mut dyn CustomEntityHost,
    owner: &CustomEntityOwner,
    id: &str,
) -> Result<(), String> {
    let Some(view) = service.get_npc(id) else {
        return Ok(());
    };
    let world = WorldId::new(view.world.clone()).map_err(|err| err.to_string())?;
    let nbt = build_nbt(&view);
    let location = Location::at(world.clone(), view.x, view.y, view.z);
    if let Some(existing) = service.take_handle(id) {
        let _ = host.remove_nbt_entity(owner, existing);
    }
    if !view.visible {
        return Ok(());
    }
    let handle = host
        .spawn_nbt_entity(owner, &world, &location, &nbt)
        .map_err(|err| err.to_string())?;
    service.set_handle(id, handle);
    Ok(())
}

fn sync_host(
    service: &NpcService,
    owner: &CustomEntityOwner,
    server: &mut dyn ServerContext,
    id: &str,
) -> Result<(), String> {
    let Some(host) = server.custom_entity_host() else {
        return Ok(());
    };
    sync_with_host(service, host, owner, id)
}

fn sync_all(
    service: &NpcService,
    owner: &CustomEntityOwner,
    server: &mut dyn ServerContext,
) -> usize {
    let ids: Vec<String> = service
        .list_npcs()
        .into_iter()
        .filter(|npc| npc.visible)
        .map(|npc| npc.id)
        .collect();
    let mut synced = 0usize;
    for id in ids {
        if sync_host(service, owner, server, &id).is_ok() {
            synced = synced.saturating_add(1);
        }
    }
    synced
}

fn register_events(
    ctx: &mut PluginContext<'_>,
    service: Arc<NpcService>,
    owner: CustomEntityOwner,
) {
    let click_service = Arc::clone(&service);
    ctx.subscribe::<PlayerInteractEntityEvent>(EventPriority::Normal, move |event, server| {
        if event.cancelled {
            return;
        }
        let mut player_info: Option<(String, WorldId)> = None;
        let _ = server.with_player(event.player, &mut |player| {
            let location = player.location();
            player_info = Some((player.name().to_owned(), location.world));
        });
        let Some((player_name, world)) = player_info else {
            return;
        };
        let mut npc_id: Option<String> = None;
        let entity = event.entity;
        let _ = server.with_world(&world, &mut |level| {
            let _ = level.with_entity(entity, &mut |entity| {
                npc_id = entity.pdc().get_string(&NPC_PDC_KEY).map(str::to_owned);
            });
        });
        let Some(npc_id) = npc_id else {
            return;
        };
        if !server
            .permissions()
            .has_permission(event.player, USE_PERMISSION)
        {
            let message = Component::text(format!(
                "[NPC] You do not have permission to interact with NPCs ({USE_PERMISSION})."
            ));
            let _ = server.with_player(event.player, &mut |player| {
                player.send_component(&message);
            });
            return;
        }
        let result = click_service.click_npc(&npc_id, event.player, &player_name, current_millis());
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(NpcError::CooldownActive) => {
                let message = Component::text("[NPC] Please wait before clicking again.");
                let _ = server.with_player(event.player, &mut |player| {
                    player.send_component(&message);
                });
                return;
            }
            Err(_) => return,
        };
        let dialogue = outcome.dialogue.join(" ");
        let commands = outcome.commands;
        let _ = server.with_player(event.player, &mut |player| {
            for command in &commands {
                let _ = player.perform_command(command);
            }
            if !dialogue.is_empty() {
                player.send_component(&Component::text(dialogue.clone()));
            }
        });
    });
    let join_service = Arc::clone(&service);
    let join_owner = owner;
    ctx.subscribe::<PlayerJoinEvent>(EventPriority::Normal, move |_event, server| {
        if join_service.config().skin_sync_on_join {
            let _ = sync_all(&join_service, &join_owner, server);
        }
    });
}

fn handle_npc_command(
    service: &NpcService,
    owner: &CustomEntityOwner,
    ctx: &CommandContext<'_>,
    server: &mut dyn ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(sub) = ctx.args.first().map(String::as_str) else {
        let usage = format!(
            "{NPC_PREFIX} Usage: /npc <create|remove|list|info|skin|pose|dialogue|command|clearcommands|move|show|hide|interact|reload>"
        );
        sink.send_message(&usage);
        return CommandResult::Usage(usage);
    };
    match sub {
        "create" => {
            let (Some(id), Some(entity_type), Some(world), Some(x_arg), Some(y_arg), Some(z_arg)) = (
                ctx.args.get(1),
                ctx.args.get(2),
                ctx.args.get(3),
                ctx.args.get(4),
                ctx.args.get(5),
                ctx.args.get(6),
            ) else {
                let usage = format!(
                    "{NPC_PREFIX} Usage: /npc create <id> <type> <world> <x> <y> <z> <display name>"
                );
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let (Some(x), Some(y), Some(z)) =
                (parse_coord(x_arg), parse_coord(y_arg), parse_coord(z_arg))
            else {
                let message = format!("{NPC_PREFIX} Coordinates must be finite numbers.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let display_name = ctx
                .args
                .iter()
                .skip(7)
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            match service.create_npc(id, entity_type, &display_name, world, x, y, z, 0.0, 0.0) {
                Ok(view) => {
                    let sync = sync_host(service, owner, server, &view.id);
                    let message = match sync {
                        Ok(()) => format!(
                            "{NPC_PREFIX} Created NPC '{}' ({}) at {} ({:.1}, {:.1}, {:.1}).",
                            view.id, view.entity_type, view.world, view.x, view.y, view.z
                        ),
                        Err(err) => format!("{NPC_PREFIX} Created but host sync failed: {err}"),
                    };
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{NPC_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "remove" => {
            let Some(id) = ctx.args.get(1) else {
                let usage = format!("{NPC_PREFIX} Usage: /npc remove <id>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            if let Some(handle) = service.take_handle(id)
                && let Some(host) = server.custom_entity_host()
            {
                let _ = host.remove_nbt_entity(owner, handle);
            }
            let removed = service.remove_npc(id);
            let message = if removed {
                format!("{NPC_PREFIX} Removed NPC '{id}'.")
            } else {
                format!("{NPC_PREFIX} NPC '{id}' was not found.")
            };
            sink.send_message(&message);
            if removed {
                CommandResult::Ok(Some(message))
            } else {
                CommandResult::Error(message)
            }
        }
        "list" => {
            let npcs = service.list_npcs();
            let message = if npcs.is_empty() {
                format!("{NPC_PREFIX} No NPCs configured.")
            } else {
                let names: Vec<String> = npcs
                    .iter()
                    .map(|npc| format!("{} ({}, {})", npc.id, npc.entity_type, npc.pose.as_str()))
                    .collect();
                format!("{NPC_PREFIX} NPCs: {}", names.join(", "))
            };
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "info" => {
            let Some(id) = ctx.args.get(1) else {
                let usage = format!("{NPC_PREFIX} Usage: /npc info <id>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let Some(view) = service.get_npc(id) else {
                let message = format!("{NPC_PREFIX} NPC '{id}' was not found.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let skin = view.skin.as_ref().map_or_else(
                || "default".to_owned(),
                |skin| skin.model.as_str().to_owned(),
            );
            let message = format!(
                "{NPC_PREFIX} {} [{}] '{}' at {} ({:.1}, {:.1}, {:.1}) pose={} skin={} dialogue={} commands={} visible={}",
                view.id,
                view.entity_type,
                view.display_name,
                view.world,
                view.x,
                view.y,
                view.z,
                view.pose.as_str(),
                skin,
                view.dialogue.len(),
                view.commands.len(),
                view.visible
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "skin" => {
            let (Some(id), Some(texture)) = (ctx.args.get(1), ctx.args.get(2)) else {
                let usage = format!("{NPC_PREFIX} Usage: /npc skin <id> <texture> [classic|slim]");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let model = ctx
                .args
                .get(3)
                .and_then(|raw| SkinModel::from_name(raw))
                .unwrap_or_default();
            if let Some(raw) = ctx.args.get(3)
                && SkinModel::from_name(raw).is_none()
            {
                let message = format!("{NPC_PREFIX} {}", NpcError::InvalidSkin);
                sink.send_message(&message);
                return CommandResult::Error(message);
            }
            match service.set_skin(id, texture, model) {
                Ok(view) => {
                    let _ = sync_host(service, owner, server, &view.id);
                    let message = format!(
                        "{NPC_PREFIX} Set skin for '{}' ({}) to {}.",
                        view.id,
                        model.as_str(),
                        texture
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{NPC_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "pose" => {
            let (Some(id), Some(raw_pose)) = (ctx.args.get(1), ctx.args.get(2)) else {
                let usage = format!("{NPC_PREFIX} Usage: /npc pose <id> <pose>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let Some(pose) = Pose::from_name(raw_pose) else {
                let message = format!("{NPC_PREFIX} {}", NpcError::InvalidPose);
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            match service.set_pose(id, pose) {
                Ok(view) => {
                    let _ = sync_host(service, owner, server, &view.id);
                    let message = format!(
                        "{NPC_PREFIX} Set pose for '{}' to {}.",
                        view.id,
                        pose.as_str()
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{NPC_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "dialogue" => {
            let Some(id) = ctx.args.get(1) else {
                let usage = format!("{NPC_PREFIX} Usage: /npc dialogue <id> <line1|line2|...>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let text = ctx
                .args
                .iter()
                .skip(2)
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            let lines: Vec<String> = text
                .split('|')
                .map(|line| line.trim().to_owned())
                .filter(|line| !line.is_empty())
                .collect();
            match service.set_dialogue(id, lines) {
                Ok(view) => {
                    let _ = sync_host(service, owner, server, &view.id);
                    let message = format!(
                        "{NPC_PREFIX} Set {} dialogue line(s) for '{}'.",
                        view.dialogue.len(),
                        view.id
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{NPC_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "command" => {
            let Some(id) = ctx.args.get(1) else {
                let usage = format!("{NPC_PREFIX} Usage: /npc command <id> <command>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let command = ctx
                .args
                .iter()
                .skip(2)
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            match service.add_command(id, &command) {
                Ok(view) => {
                    let _ = sync_host(service, owner, server, &view.id);
                    let message = format!(
                        "{NPC_PREFIX} Added click command to '{}' ({} total).",
                        view.id,
                        view.commands.len()
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{NPC_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "clearcommands" => {
            let Some(id) = ctx.args.get(1) else {
                let usage = format!("{NPC_PREFIX} Usage: /npc clearcommands <id>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            match service.clear_commands(id) {
                Ok(view) => {
                    let _ = sync_host(service, owner, server, &view.id);
                    let message = format!("{NPC_PREFIX} Cleared commands for '{}'.", view.id);
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{NPC_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "move" => {
            let (Some(id), Some(world), Some(x_arg), Some(y_arg), Some(z_arg)) = (
                ctx.args.get(1),
                ctx.args.get(2),
                ctx.args.get(3),
                ctx.args.get(4),
                ctx.args.get(5),
            ) else {
                let usage = format!("{NPC_PREFIX} Usage: /npc move <id> <world> <x> <y> <z>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let (Some(x), Some(y), Some(z)) =
                (parse_coord(x_arg), parse_coord(y_arg), parse_coord(z_arg))
            else {
                let message = format!("{NPC_PREFIX} Coordinates must be finite numbers.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            match service.move_npc(id, world, x, y, z) {
                Ok(view) => {
                    let _ = sync_host(service, owner, server, &view.id);
                    let message = format!(
                        "{NPC_PREFIX} Moved '{}' to {} ({:.1}, {:.1}, {:.1}).",
                        view.id, view.world, view.x, view.y, view.z
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{NPC_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "show" | "hide" => {
            let Some(id) = ctx.args.get(1) else {
                let usage = format!("{NPC_PREFIX} Usage: /npc {sub} <id>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let visible = sub == "show";
            match service.set_visible(id, visible) {
                Ok(view) => {
                    let _ = sync_host(service, owner, server, &view.id);
                    let message = format!(
                        "{NPC_PREFIX} NPC '{}' is now {}.",
                        view.id,
                        if view.visible { "visible" } else { "hidden" }
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{NPC_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "interact" => {
            let Some(id) = ctx.args.get(1) else {
                let usage = format!("{NPC_PREFIX} Usage: /npc interact <id>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let player = ctx.actor.player_id().unwrap_or_else(|| PlayerId::new(0));
            match service.interact(id, player, ctx.actor.name()) {
                Ok(outcome) => {
                    let dialogue = if outcome.dialogue.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", outcome.dialogue.join(" "))
                    };
                    let message = format!(
                        "{NPC_PREFIX} {} ({} interaction(s)){} Commands: {}",
                        outcome.npc_id,
                        outcome.interaction_count,
                        dialogue,
                        if outcome.commands.is_empty() {
                            "none".to_owned()
                        } else {
                            outcome.commands.join("; ")
                        }
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{NPC_PREFIX} {err}");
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
                        "{NPC_PREFIX} Reloaded {CONFIG_PATH} (allowed={}, cooldown_ms={}, skin_sync_on_join={})",
                        config.allowed_commands.join(","),
                        config.click_cooldown_ms,
                        config.skin_sync_on_join
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{NPC_PREFIX} Reload failed: {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        other => {
            let message = format!("{NPC_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&message);
            CommandResult::Usage(message)
        }
    }
}

impl Plugin for SunriseNpcsPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let config_result = {
            let store = ctx.config();
            let loaded = load_config(&store);
            if !store.exists(CONFIG_PATH) {
                let config = NpcConfig::default().normalized();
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
                NpcConfig::default().normalized()
            }
        };
        self.service.replace_config(config);
        self.service.set_data_dir(ctx.data_dir());
        if let Err(err) = self.service.load_state() {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to load state: {err}"));
        }
        let service = Arc::clone(&self.service);
        let owner = ctx.custom_entity_owner();
        let event_owner = owner.clone();
        ctx.register_command(
            CommandSpec::new("npc")
                .alias("npcs")
                .permission(ADMIN_PERMISSION)
                .description("Create and manage interactive NPCs")
                .usage("/npc <create|remove|list|info|skin|pose|dialogue|command|clearcommands|move|show|hide|interact|reload>")
                .subcommand(CommandSpec::new("list"))
                .subcommand(CommandSpec::new("reload"))
                .subcommand(
                    CommandSpec::new("create")
                        .arg(ArgSpec::required("id"))
                        .arg(ArgSpec::required("type"))
                        .arg(ArgSpec::required("world"))
                        .arg(ArgSpec::required("x"))
                        .arg(ArgSpec::required("y"))
                        .arg(ArgSpec::required("z"))
                        .arg(
                            ArgSpec::required("display_name")
                                .with_type(ArgumentType::GreedyString),
                        ),
                )
                .subcommand(CommandSpec::new("remove").arg(ArgSpec::required("id")))
                .subcommand(CommandSpec::new("info").arg(ArgSpec::required("id")))
                .subcommand(
                    CommandSpec::new("skin")
                        .arg(ArgSpec::required("id"))
                        .arg(ArgSpec::required("texture"))
                        .arg(ArgSpec::optional("model")),
                )
                .subcommand(
                    CommandSpec::new("pose")
                        .arg(ArgSpec::required("id"))
                        .arg(ArgSpec::required("pose")),
                )
                .subcommand(
                    CommandSpec::new("dialogue")
                        .arg(ArgSpec::required("id"))
                        .arg(ArgSpec::required("lines").with_type(ArgumentType::GreedyString)),
                )
                .subcommand(
                    CommandSpec::new("command")
                        .arg(ArgSpec::required("id"))
                        .arg(
                            ArgSpec::required("command")
                                .with_type(ArgumentType::GreedyString),
                        ),
                )
                .subcommand(
                    CommandSpec::new("clearcommands").arg(ArgSpec::required("id")),
                )
                .subcommand(
                    CommandSpec::new("move")
                        .arg(ArgSpec::required("id"))
                        .arg(ArgSpec::required("world"))
                        .arg(ArgSpec::required("x"))
                        .arg(ArgSpec::required("y"))
                        .arg(ArgSpec::required("z")),
                )
                .subcommand(CommandSpec::new("show").arg(ArgSpec::required("id")))
                .subcommand(CommandSpec::new("hide").arg(ArgSpec::required("id")))
                .subcommand(CommandSpec::new("interact").arg(ArgSpec::required("id"))),
            Box::new(move |command_ctx, server, sink| {
                handle_npc_command(&service, &owner, command_ctx, server, sink)
            }),
        )?;
        register_events(ctx, Arc::clone(&self.service), event_owner);
        ctx.register_service(Arc::clone(&self.service))?;
        ctx.logger().info(PLUGIN_NAME, "enabled");
        Ok(())
    }

    fn on_disable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let owner = ctx.custom_entity_owner();
        let handles = self.service.take_all_handles();
        if !handles.is_empty()
            && let Some(host) = ctx.server().custom_entity_host()
        {
            for handle in handles {
                let _ = host.remove_nbt_entity(&owner, handle);
            }
        }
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
    fn create_validation_and_duplicate() {
        let service = NpcService::new();
        assert_eq!(
            service.create_npc(
                "bad id", "villager", "Guide", "world", 0.0, 64.0, 0.0, 0.0, 0.0
            ),
            Err(NpcError::InvalidId)
        );
        assert_eq!(
            service.create_npc(
                "guide",
                "bad type!",
                "Guide",
                "world",
                0.0,
                64.0,
                0.0,
                0.0,
                0.0
            ),
            Err(NpcError::InvalidEntityType)
        );
        assert_eq!(
            service.create_npc("guide", "villager", "", "world", 0.0, 64.0, 0.0, 0.0, 0.0),
            Err(NpcError::InvalidDisplayName)
        );
        assert_eq!(
            service.create_npc(
                "guide",
                "villager",
                "Guide",
                "world",
                f64::INFINITY,
                64.0,
                0.0,
                0.0,
                0.0
            ),
            Err(NpcError::InvalidCoords)
        );
        let view = ok(service.create_npc(
            "guide", "villager", "Guide", "world", 2.5, 64.0, -1.5, 90.0, 0.0,
        ));
        assert_eq!(view.id, "guide");
        assert_eq!(view.entity_type, "villager");
        assert_eq!(view.pose, Pose::Standing);
        assert!(view.skin.is_none());
        assert_eq!(
            service.create_npc(
                "guide", "villager", "Other", "world", 0.0, 64.0, 0.0, 0.0, 0.0
            ),
            Err(NpcError::AlreadyExists)
        );
    }

    #[test]
    fn skin_pose_dialogue_and_click_commands() {
        let service = NpcService::new();
        ok(service.create_npc(
            "guide", "villager", "Guide", "world", 0.0, 64.0, 0.0, 0.0, 0.0,
        ));
        let skinned = ok(service.set_skin("guide", "textures/entity/guide", SkinModel::Slim));
        let skin = match &skinned.skin {
            Some(skin) => skin,
            None => panic!("expected skin"),
        };
        assert_eq!(skin.texture, "textures/entity/guide");
        assert_eq!(skin.model, SkinModel::Slim);
        assert_eq!(
            service.set_skin("guide", "bad texture", SkinModel::Classic),
            Err(NpcError::InvalidSkin)
        );
        let posed = ok(service.set_pose("guide", Pose::Sitting));
        assert_eq!(posed.pose, Pose::Sitting);
        let dialogued = ok(service.set_dialogue(
            "guide",
            vec![
                "Welcome {player}!".to_owned(),
                "Talk to me anytime.".to_owned(),
            ],
        ));
        assert_eq!(dialogued.dialogue.len(), 2);
        assert_eq!(
            service.set_dialogue("guide", vec![]),
            Err(NpcError::InvalidDialogue)
        );
        let commanded = ok(service.add_command("guide", "/say hello {player}"));
        assert_eq!(commanded.commands, vec!["say hello {player}".to_owned()]);
        assert_eq!(
            service.add_command("guide", ""),
            Err(NpcError::InvalidCommand)
        );
        for index in 0..MAX_COMMANDS - 1 {
            ok(service.add_command("guide", &format!("say line{index}")));
        }
        assert_eq!(
            service.add_command("guide", "say overflow"),
            Err(NpcError::TooManyCommands)
        );

        let outcome = ok(service.interact("guide", player(1), "Steve"));
        assert_eq!(outcome.npc_id, "guide");
        assert_eq!(outcome.player_name, "Steve");
        assert_eq!(outcome.dialogue[0], "Welcome Steve!");
        assert_eq!(outcome.commands[0], "say hello Steve");
        assert_eq!(outcome.interaction_count, 1);
        let outcome = ok(service.interact("guide", player(1), "Steve"));
        assert_eq!(outcome.interaction_count, 2);
        assert_eq!(
            service.interact("missing", player(1), "Steve"),
            Err(NpcError::NotFound)
        );
        let cleared = ok(service.clear_commands("guide"));
        assert!(cleared.commands.is_empty());
        let bare = ok(service.clear_skin("guide"));
        assert!(bare.skin.is_none());
    }

    #[test]
    fn move_visibility_remove_and_panel() {
        let service = NpcService::new();
        ok(service.create_npc(
            "banker", "villager", "Banker", "world", 0.0, 64.0, 0.0, 0.0, 0.0,
        ));
        let moved = ok(service.move_npc("banker", "world_nether", 5.0, 70.0, -3.0));
        assert_eq!(moved.world, "world_nether");
        assert_eq!(moved.x, 5.0);
        let hidden = ok(service.set_visible("banker", false));
        assert!(!hidden.visible);
        ok(service.set_skin("banker", "textures/entity/banker", SkinModel::Classic));
        let snapshot = service.panel_snapshot();
        assert_eq!(snapshot.plugin, PLUGIN_NAME);
        assert_eq!(snapshot.npcs, 1);
        assert_eq!(snapshot.visible, 0);
        assert_eq!(snapshot.with_skin, 1);
        assert_eq!(snapshot.dialogue_lines, 1);
        let value: serde_json::Value = ok(serde_json::from_str(&service.panel_snapshot_json()));
        assert_eq!(value["plugin"], PLUGIN_NAME);
        assert_eq!(value["npcs"], 1);
        assert_eq!(value["with_skin"], 1);
        assert!(!service.panel_snapshot_json().contains("Banker"));
        assert!(!service.panel_snapshot_json().contains("textures/entity"));
        let _ = format!("{:?}", service.panel_descriptor());
        assert!(service.remove_npc("banker"));
        assert!(!service.remove_npc("banker"));
        assert_eq!(service.panel_snapshot().total_removed, 1);
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sunrise-npcs-{tag}-{}-{}",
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

    #[test]
    fn crash_restart_restores_npcs_skin_pose_and_commands() {
        let dir = temp_dir("restart");
        let service = NpcService::new();
        service.set_data_dir(dir.clone());
        ok(service.create_npc(
            "guide", "villager", "Guide", "world", 1.0, 64.0, -2.0, 90.0, 5.0,
        ));
        ok(service.set_skin("guide", "textures/entity/guide", SkinModel::Slim));
        ok(service.set_pose("guide", Pose::Sitting));
        ok(service.add_command("guide", "/say welcome {player}"));
        service.persist_state().expect("persist");

        let restarted = NpcService::new();
        restarted.set_data_dir(dir.clone());
        assert!(ok(restarted.load_state()));
        let view = ok(restarted.get_npc("guide").ok_or("missing npc"));
        assert_eq!(view.pose, Pose::Sitting);
        assert_eq!(
            view.skin.as_ref().map(|skin| skin.model),
            Some(SkinModel::Slim)
        );
        assert_eq!(view.commands, vec!["say welcome {player}".to_owned()]);
        assert_eq!(restarted.panel_snapshot().total_created, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn click_allowlist_cooldown_and_token_sanitization() {
        let service = NpcService::new();
        service.replace_config(NpcConfig {
            allowed_commands: vec!["say".to_owned()],
            click_cooldown_ms: 1_000,
            ..NpcConfig::default()
        });
        ok(service.create_npc(
            "guide", "villager", "Guide", "world", 0.0, 64.0, 0.0, 0.0, 0.0,
        ));
        ok(service.set_dialogue("guide", vec!["Hi {player}".to_owned()]));
        ok(service.add_command("guide", "say hi {player}"));
        ok(service.add_command("guide", "op {player}"));
        let outcome = ok(service.click_npc("guide", player(1), "Steve; kill", 1_000));
        assert_eq!(outcome.dialogue[0], "Hi Steve; kill");
        assert_eq!(outcome.commands, vec!["say hi Stevekill".to_owned()]);
        assert_eq!(outcome.blocked_commands, vec!["op Stevekill".to_owned()]);
        assert_eq!(outcome.interaction_count, 1);
        assert_eq!(
            service.click_npc("guide", player(1), "Steve", 1_500),
            Err(NpcError::CooldownActive)
        );
        ok(service.click_npc("guide", player(1), "Steve", 2_000));
    }

    #[test]
    fn skin_sync_updates_host_nbt() {
        use sunrise_plugin_sdk::custom_entity::CustomEntityEngine;

        let mut host = LiveServerHost::new();
        let owner = host.plugin_context(PLUGIN_NAME).custom_entity_owner();
        let service = NpcService::new();
        ok(service.create_npc(
            "guide", "villager", "Guide", "world", 0.0, 64.0, 0.0, 0.0, 0.0,
        ));
        ok(service.set_skin("guide", "textures/entity/guide", SkinModel::Slim));
        let mut engine = CustomEntityEngine::new();
        sync_with_host(&service, &mut engine, &owner, "guide").expect("spawn");
        let handle = ok(service.handle("guide").ok_or("missing handle"));
        let nbt = ok(engine.entity_nbt(handle).ok_or("missing nbt"));
        assert_eq!(
            nbt.get_string("skin_texture"),
            Some("textures/entity/guide")
        );
        assert_eq!(nbt.get_string("skin_model"), Some("slim"));
        assert_eq!(engine.custom_entity_count(&owner), 1);
    }

    #[test]
    fn click_event_enforces_permission_and_executes_allowlisted_command() {
        use sunrise_plugin_sdk::entity::EquipmentSlot;
        use sunrise_plugin_sdk::event::dispatch_event;
        use sunrise_plugin_sdk::pdc::PdcValue;
        use sunrise_plugin_sdk::permission::DenyAll;
        use sunrise_plugin_sdk::player::MockPlayer;
        use sunrise_plugin_sdk::world::{MockWorld, World};

        let dir = temp_dir("click_event");
        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        let plugin = SunriseNpcsPlugin::new();
        let service = plugin.service();
        let mut manager = PluginManager::new();
        assert!(manager.register(Box::new(plugin)).is_ok());
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        ok(service.create_npc(
            "guide", "villager", "Guide", "world", 0.0, 64.0, 0.0, 0.0, 0.0,
        ));
        ok(service.add_command("guide", "say hello {player}"));
        let world = ok(WorldId::new("world"));
        let mut mock_world = MockWorld::new(world.clone());
        let entity = ok(World::spawn_entity(
            &mut mock_world,
            ok(NamespacedKey::minecraft("armor_stand")),
            Location::at(world.clone(), 0.0, 64.0, 0.0),
        ));
        let _ = mock_world.with_entity(entity, &mut |entity| {
            entity
                .pdc_mut()
                .set(NPC_PDC_KEY.clone(), PdcValue::String("guide".to_owned()));
        });
        host.server_mut().add_world(mock_world);
        let steve = player(1);
        let alex = player(2);
        host.server_mut().add_player(MockPlayer::new(
            steve,
            "Steve",
            Location::at(world.clone(), 1.0, 64.0, 0.0),
        ));
        host.server_mut().add_player(MockPlayer::new(
            alex,
            "Alex",
            Location::at(world.clone(), 1.0, 64.0, 0.0),
        ));
        let mut event = PlayerInteractEntityEvent {
            player: steve,
            entity,
            hand: EquipmentSlot::Hand,
            cancelled: false,
        };
        ok(dispatch_event(&mut host, &mut event));
        let steve_view = ok(host.server().mock_player(steve).ok_or("missing player"));
        assert_eq!(
            steve_view.performed_commands(),
            ["say hello Steve".to_owned()].as_slice()
        );

        host.server_mut().set_permission_provider(Box::new(DenyAll));
        let mut denied = PlayerInteractEntityEvent {
            player: alex,
            entity,
            hand: EquipmentSlot::Hand,
            cancelled: false,
        };
        ok(dispatch_event(&mut host, &mut denied));
        let alex_view = ok(host.server().mock_player(alex).ok_or("missing player"));
        assert!(alex_view.performed_commands().is_empty());
        assert!(
            alex_view
                .sent_components()
                .iter()
                .any(|c| c.to_plain_text().contains("permission"))
        );
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn config_round_trip_is_normalized() {
        use sunrise_plugin_sdk::config::MemoryConfigStore;

        let store = MemoryConfigStore::new();
        let config = NpcConfig {
            allowed_commands: vec![" SAY ".to_owned(), "bad command!".to_owned()],
            click_cooldown_ms: u64::MAX,
            skin_sync_on_join: false,
        };
        let normalized = config.clone().normalized();
        assert_eq!(normalized.allowed_commands, vec!["say".to_owned()]);
        assert_eq!(normalized.click_cooldown_ms, 300_000);
        ok(save_config(&store, &config));
        assert_eq!(ok(load_config(&store)), normalized);
    }

    #[test]
    fn lifecycle() {
        let dir = temp_dir("lifecycle");
        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        let mut manager = PluginManager::new();
        assert!(manager.register(Box::new(SunriseNpcsPlugin::new())).is_ok());
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }
}
