#![forbid(unsafe_code)]
//! `sunrise-holograms`: persistent multi-line and paginated holograms with placeholder expansion.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::brigadier::ArgumentType;
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::{ClickEvent, Component};
use sunrise_plugin_sdk::config::{ConfigStore, ScopedConfigStore};
use sunrise_plugin_sdk::error::{SdkError, SdkResult};
use sunrise_plugin_sdk::folia::FoliaTaskId;
use sunrise_plugin_sdk::hologram::{HologramHost, HologramOwner, TextDisplayHandle};
use sunrise_plugin_sdk::identity::{PlayerId, WorldId};
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext, ServerContext};
use sunrise_plugin_sdk::spatial::Location;
use sunrise_plugin_sdk::text::strip_color_codes;
use sunrise_plugin_sdk::world_services::PlaceholderResolver;

mod storage;
use crate::storage::{atomic_write, confined_read_path, confined_write_path};

pub const PLUGIN_NAME: &str = "sunrise-holograms";
pub const HOLO_PREFIX: &str = "[Holo]";
pub const ADMIN_PERMISSION: &str = "sunrise.holograms.admin";
pub const VIEW_PERMISSION: &str = "sunrise.holograms.view";
pub const CONFIG_PATH: &str = "holograms.toml";
pub const STATE_FILE: &str = "holograms-state.json";
const STATE_VERSION: u32 = 1;
pub const MAX_HOLOGRAMS: usize = 256;
pub const MAX_LINES: usize = 64;
pub const MAX_LINE_LEN: usize = 128;
pub const MAX_TOTAL_LINE_BYTES: usize = 4096;
pub const MIN_PAGE_SIZE: usize = 1;
pub const MAX_PAGE_SIZE: usize = 20;
pub const DEFAULT_PAGE_SIZE: usize = 5;
pub const MAX_COORD: f64 = 30_000_000.0;
pub const DEFAULT_REFRESH_INTERVAL_TICKS: u64 = 100;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HologramConfig {
    pub refresh_enabled: bool,
    pub refresh_interval_ticks: u64,
    pub default_page_size: usize,
}

impl Default for HologramConfig {
    fn default() -> Self {
        Self {
            refresh_enabled: true,
            refresh_interval_ticks: DEFAULT_REFRESH_INTERVAL_TICKS,
            default_page_size: DEFAULT_PAGE_SIZE,
        }
    }
}

impl HologramConfig {
    #[must_use]
    pub fn normalized(mut self) -> Self {
        self.refresh_interval_ticks = self.refresh_interval_ticks.clamp(20, 7_200);
        self.default_page_size = self.default_page_size.clamp(MIN_PAGE_SIZE, MAX_PAGE_SIZE);
        self
    }
}

pub fn load_config(store: &dyn ConfigStore) -> SdkResult<HologramConfig> {
    match store.load_raw(CONFIG_PATH)? {
        Some(raw) => toml::from_str::<HologramConfig>(&raw)
            .map(HologramConfig::normalized)
            .map_err(|err| SdkError::ConfigError(format!("invalid {CONFIG_PATH}: {err}"))),
        None => Ok(HologramConfig::default().normalized()),
    }
}

pub fn save_config(store: &dyn ConfigStore, config: &HologramConfig) -> SdkResult<()> {
    let normalized = config.clone().normalized();
    let raw = toml::to_string(&normalized)
        .map_err(|err| SdkError::ConfigError(format!("failed to render {CONFIG_PATH}: {err}")))?;
    store.save_raw(CONFIG_PATH, &raw)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HologramError {
    InvalidName,
    InvalidWorld,
    InvalidCoords,
    InvalidLines,
    InvalidPageSize,
    InvalidPage,
    AlreadyExists,
    NotFound,
    TooManyHolograms,
    InvalidPersistence,
    InvalidClick,
}

impl fmt::Display for HologramError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName => {
                f.write_str("hologram name must be 1-32 letters, digits, '_', '-' or '.'")
            }
            Self::InvalidWorld => f.write_str("world name must be 1-64 characters"),
            Self::InvalidCoords => f.write_str("coordinates must be finite numbers within range"),
            Self::InvalidLines => {
                f.write_str("hologram needs 1-64 lines of 1-128 printable characters")
            }
            Self::InvalidPageSize => f.write_str("lines per page must be between 1 and 20"),
            Self::InvalidPage => f.write_str("page number is out of range"),
            Self::AlreadyExists => f.write_str("a hologram with that name already exists"),
            Self::NotFound => f.write_str("hologram was not found"),
            Self::TooManyHolograms => f.write_str("hologram limit reached"),
            Self::InvalidPersistence => f.write_str("hologram persistence payload is invalid"),
            Self::InvalidClick => f.write_str("click command must be 1-128 printable characters"),
        }
    }
}

impl std::error::Error for HologramError {}

fn valid_name(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty()
        && trimmed.len() <= 32
        && trimmed.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-' || byte == b'.'
        })
}

fn valid_world(world: &str) -> bool {
    let trimmed = world.trim();
    !trimmed.is_empty() && trimmed.len() <= 64 && !trimmed.chars().any(char::is_control)
}

fn valid_coords(x: f64, y: f64, z: f64) -> bool {
    [x, y, z]
        .into_iter()
        .all(|value| value.is_finite() && value.abs() <= MAX_COORD)
}

/// Escapes display text so user or placeholder content is always rendered literally.
#[must_use]
pub fn escape_text(input: &str) -> String {
    strip_color_codes(input)
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>()
        .trim()
        .to_owned()
}

fn sanitize_click_command(raw: &str) -> Result<Option<String>, HologramError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    let command = trimmed.strip_prefix('/').unwrap_or(trimmed).trim();
    if command.is_empty()
        || command.chars().count() > MAX_LINE_LEN
        || command.chars().any(char::is_control)
        || command.contains('\u{00a7}')
    {
        return Err(HologramError::InvalidClick);
    }
    Ok(Some(command.to_owned()))
}

fn valid_line(line: &str) -> bool {
    let trimmed = line.trim();
    !trimmed.is_empty()
        && trimmed.chars().count() <= MAX_LINE_LEN
        && !trimmed.chars().any(char::is_control)
}

fn valid_lines(lines: &[String]) -> bool {
    if lines.is_empty() || lines.len() > MAX_LINES {
        return false;
    }
    if lines.iter().any(|line| !valid_line(line)) {
        return false;
    }
    lines.iter().map(|line| line.trim().len()).sum::<usize>() <= MAX_TOTAL_LINE_BYTES
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct HologramView {
    pub name: String,
    pub world: String,
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub lines: Vec<String>,
    pub page: usize,
    pub pages: usize,
    pub page_size: usize,
    pub visible: bool,
    pub click_command: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct HologramRender {
    pub name: String,
    pub world: String,
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub page: usize,
    pub pages: usize,
    pub lines: Vec<String>,
    pub visible: bool,
    pub click_command: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PersistedHologram {
    pub name: String,
    pub world: String,
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub lines: Vec<String>,
    pub page: usize,
    pub page_size: usize,
    pub visible: bool,
    #[serde(default)]
    pub click_command: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HologramPanelSnapshot {
    pub plugin: String,
    pub holograms: usize,
    pub visible: usize,
    pub total_lines: usize,
    pub total_pages: usize,
    pub placeholder_lines: usize,
    pub host_handles: usize,
    pub total_created: u64,
    pub total_removed: u64,
    pub total_page_turns: u64,
    pub total_refreshes: u64,
    pub revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HologramRecord {
    name: String,
    world: String,
    x: u64,
    y: u64,
    z: u64,
    lines: Vec<String>,
    page: usize,
    page_size: usize,
    visible: bool,
    click_command: Option<String>,
}

impl HologramRecord {
    fn x(&self) -> f64 {
        f64::from_bits(self.x)
    }

    fn y(&self) -> f64 {
        f64::from_bits(self.y)
    }

    fn z(&self) -> f64 {
        f64::from_bits(self.z)
    }

    fn pages(&self) -> usize {
        self.lines.len().div_ceil(self.page_size).max(1)
    }

    fn view(&self) -> HologramView {
        HologramView {
            name: self.name.clone(),
            world: self.world.clone(),
            x: self.x(),
            y: self.y(),
            z: self.z(),
            lines: self.lines.clone(),
            page: self.page,
            pages: self.pages(),
            page_size: self.page_size,
            visible: self.visible,
            click_command: self.click_command.clone(),
        }
    }

    fn persisted(&self) -> PersistedHologram {
        PersistedHologram {
            name: self.name.clone(),
            world: self.world.clone(),
            x: self.x(),
            y: self.y(),
            z: self.z(),
            lines: self.lines.clone(),
            page: self.page,
            page_size: self.page_size,
            visible: self.visible,
            click_command: self.click_command.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DisplayPlacement {
    world: String,
    x: u64,
    y: u64,
    z: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    holograms: Vec<PersistedHologram>,
    #[serde(default)]
    total_created: u64,
    #[serde(default)]
    total_removed: u64,
    #[serde(default)]
    total_page_turns: u64,
    #[serde(default)]
    total_refreshes: u64,
}

struct HologramState {
    holograms: BTreeMap<String, HologramRecord>,
    handles: BTreeMap<String, TextDisplayHandle>,
    placements: BTreeMap<String, DisplayPlacement>,
    config: HologramConfig,
    total_created: u64,
    total_removed: u64,
    total_page_turns: u64,
    total_refreshes: u64,
    revision: u64,
}

pub struct HologramService {
    state: Mutex<HologramState>,
    data_dir: Mutex<Option<PathBuf>>,
    write_lock: Arc<Mutex<()>>,
    last_written_revision: Arc<Mutex<u64>>,
}

impl HologramService {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(HologramState {
                holograms: BTreeMap::new(),
                handles: BTreeMap::new(),
                placements: BTreeMap::new(),
                config: HologramConfig::default().normalized(),
                total_created: 0,
                total_removed: 0,
                total_page_turns: 0,
                total_refreshes: 0,
                revision: 0,
            }),
            data_dir: Mutex::new(None),
            write_lock: Arc::new(Mutex::new(())),
            last_written_revision: Arc::new(Mutex::new(0)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HologramState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[must_use]
    pub fn config(&self) -> HologramConfig {
        self.lock().config.clone()
    }

    pub fn replace_config(&self, config: HologramConfig) {
        self.lock().config = config.normalized();
    }

    pub fn reload_config(&self, store: &dyn ConfigStore) -> SdkResult<HologramConfig> {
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
            holograms: state
                .holograms
                .values()
                .map(HologramRecord::persisted)
                .collect(),
            total_created: state.total_created,
            total_removed: state.total_removed,
            total_page_turns: state.total_page_turns,
            total_refreshes: state.total_refreshes,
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
        let mut restored = BTreeMap::new();
        for entry in stored.holograms {
            if !valid_name(&entry.name)
                || !valid_world(&entry.world)
                || !valid_coords(entry.x, entry.y, entry.z)
                || !valid_lines(&entry.lines)
                || !(MIN_PAGE_SIZE..=MAX_PAGE_SIZE).contains(&entry.page_size)
            {
                return Err("invalid persisted hologram".to_owned());
            }
            let click = match &entry.click_command {
                Some(raw) => sanitize_click_command(raw).map_err(|err| err.to_string())?,
                None => None,
            };
            let name = entry.name.trim().to_owned();
            if restored.contains_key(&name) {
                return Err("duplicate persisted hologram".to_owned());
            }
            let page_count = entry.lines.len().div_ceil(entry.page_size).max(1);
            if entry.page >= page_count {
                return Err("persisted hologram page out of range".to_owned());
            }
            restored.insert(
                name.clone(),
                HologramRecord {
                    name,
                    world: entry.world.trim().to_owned(),
                    x: entry.x.to_bits(),
                    y: entry.y.to_bits(),
                    z: entry.z.to_bits(),
                    lines: entry
                        .lines
                        .into_iter()
                        .map(|line| escape_text(&line))
                        .collect(),
                    page: entry.page,
                    page_size: entry.page_size,
                    visible: entry.visible,
                    click_command: click,
                },
            );
        }
        let mut state = self.lock();
        state.holograms = restored;
        state.handles.clear();
        state.placements.clear();
        state.total_created = stored.total_created;
        state.total_removed = stored.total_removed;
        state.total_page_turns = stored.total_page_turns;
        state.total_refreshes = stored.total_refreshes;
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
    pub fn create_hologram(
        &self,
        name: &str,
        world: &str,
        x: f64,
        y: f64,
        z: f64,
        lines: Vec<String>,
        page_size: usize,
    ) -> Result<HologramView, HologramError> {
        if !valid_name(name) {
            return Err(HologramError::InvalidName);
        }
        if !valid_world(world) {
            return Err(HologramError::InvalidWorld);
        }
        if !valid_coords(x, y, z) {
            return Err(HologramError::InvalidCoords);
        }
        if !valid_lines(&lines) {
            return Err(HologramError::InvalidLines);
        }
        if !(MIN_PAGE_SIZE..=MAX_PAGE_SIZE).contains(&page_size) {
            return Err(HologramError::InvalidPageSize);
        }
        let name = name.trim().to_owned();
        let mut state = self.lock();
        if state.holograms.contains_key(&name) {
            return Err(HologramError::AlreadyExists);
        }
        if state.holograms.len() >= MAX_HOLOGRAMS {
            return Err(HologramError::TooManyHolograms);
        }
        let record = HologramRecord {
            name: name.clone(),
            world: world.trim().to_owned(),
            x: x.to_bits(),
            y: y.to_bits(),
            z: z.to_bits(),
            lines: lines.into_iter().map(|line| escape_text(&line)).collect(),
            page: 0,
            page_size,
            visible: true,
            click_command: None,
        };
        let view = record.view();
        state.holograms.insert(name, record);
        state.total_created = state.total_created.saturating_add(1);
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    pub fn remove_hologram(&self, name: &str) -> bool {
        let mut state = self.lock();
        let removed = state.holograms.remove(name).is_some();
        state.handles.remove(name);
        state.placements.remove(name);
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
    pub fn get_hologram(&self, name: &str) -> Option<HologramView> {
        self.lock().holograms.get(name).map(HologramRecord::view)
    }

    #[must_use]
    pub fn list_holograms(&self) -> Vec<HologramView> {
        self.lock()
            .holograms
            .values()
            .map(HologramRecord::view)
            .collect()
    }

    pub fn set_lines(&self, name: &str, lines: Vec<String>) -> Result<HologramView, HologramError> {
        if !valid_lines(&lines) {
            return Err(HologramError::InvalidLines);
        }
        let mut state = self.lock();
        let Some(record) = state.holograms.get_mut(name) else {
            return Err(HologramError::NotFound);
        };
        record.lines = lines.into_iter().map(|line| escape_text(&line)).collect();
        record.page = record.page.min(record.pages() - 1);
        let view = record.view();
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    pub fn set_page_size(
        &self,
        name: &str,
        page_size: usize,
    ) -> Result<HologramView, HologramError> {
        if !(MIN_PAGE_SIZE..=MAX_PAGE_SIZE).contains(&page_size) {
            return Err(HologramError::InvalidPageSize);
        }
        let mut state = self.lock();
        let Some(record) = state.holograms.get_mut(name) else {
            return Err(HologramError::NotFound);
        };
        record.page_size = page_size;
        record.page = record.page.min(record.pages() - 1);
        let view = record.view();
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    pub fn set_page(&self, name: &str, page: usize) -> Result<HologramView, HologramError> {
        let mut state = self.lock();
        let Some(record) = state.holograms.get_mut(name) else {
            return Err(HologramError::NotFound);
        };
        if page >= record.pages() {
            return Err(HologramError::InvalidPage);
        }
        record.page = page;
        let view = record.view();
        state.total_page_turns = state.total_page_turns.saturating_add(1);
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    pub fn turn_page(&self, name: &str, delta: i64) -> Result<HologramView, HologramError> {
        let mut state = self.lock();
        let Some(record) = state.holograms.get_mut(name) else {
            return Err(HologramError::NotFound);
        };
        let pages = record.pages() as i64;
        let next = (record.page as i64 + delta).rem_euclid(pages);
        record.page = next as usize;
        let view = record.view();
        state.total_page_turns = state.total_page_turns.saturating_add(1);
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    pub fn move_hologram(
        &self,
        name: &str,
        world: &str,
        x: f64,
        y: f64,
        z: f64,
    ) -> Result<HologramView, HologramError> {
        if !valid_world(world) {
            return Err(HologramError::InvalidWorld);
        }
        if !valid_coords(x, y, z) {
            return Err(HologramError::InvalidCoords);
        }
        let mut state = self.lock();
        let Some(record) = state.holograms.get_mut(name) else {
            return Err(HologramError::NotFound);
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

    pub fn set_visible(&self, name: &str, visible: bool) -> Result<HologramView, HologramError> {
        let mut state = self.lock();
        let Some(record) = state.holograms.get_mut(name) else {
            return Err(HologramError::NotFound);
        };
        record.visible = visible;
        let view = record.view();
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    pub fn set_click_command(
        &self,
        name: &str,
        raw: Option<&str>,
    ) -> Result<HologramView, HologramError> {
        let click = match raw {
            Some(raw) => sanitize_click_command(raw)?,
            None => None,
        };
        let mut state = self.lock();
        let Some(record) = state.holograms.get_mut(name) else {
            return Err(HologramError::NotFound);
        };
        record.click_command = click;
        let view = record.view();
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    #[must_use]
    pub fn render(
        &self,
        name: &str,
        resolver: Option<&Arc<dyn PlaceholderResolver>>,
        player: Option<PlayerId>,
    ) -> Option<HologramRender> {
        let record = self.lock().holograms.get(name).cloned()?;
        let pages = record.pages();
        let page = record.page.min(pages - 1);
        let start = page * record.page_size;
        let end = (start + record.page_size).min(record.lines.len());
        let mut lines: Vec<String> = record.lines[start..end]
            .iter()
            .map(|line| match resolver {
                Some(resolver) => escape_text(&resolver.resolve(player, line)),
                None => line.clone(),
            })
            .collect();
        if pages > 1 {
            lines.push(format!("-- Page {}/{} --", page + 1, pages));
        }
        Some(HologramRender {
            name: record.name.clone(),
            world: record.world.clone(),
            x: record.x(),
            y: record.y(),
            z: record.z(),
            page,
            pages,
            lines,
            visible: record.visible,
            click_command: record.click_command.clone(),
        })
    }

    #[must_use]
    pub fn handle(&self, name: &str) -> Option<TextDisplayHandle> {
        self.lock().handles.get(name).copied()
    }

    pub fn set_handle(&self, name: &str, handle: TextDisplayHandle) {
        self.lock().handles.insert(name.to_owned(), handle);
    }

    pub fn take_handle(&self, name: &str) -> Option<TextDisplayHandle> {
        self.lock().handles.remove(name)
    }

    pub fn take_all_handles(&self) -> Vec<TextDisplayHandle> {
        let mut state = self.lock();
        let handles: Vec<TextDisplayHandle> = state.handles.values().copied().collect();
        state.handles.clear();
        state.placements.clear();
        handles
    }

    fn placement(&self, name: &str) -> Option<DisplayPlacement> {
        self.lock().placements.get(name).cloned()
    }

    fn set_placement(&self, name: &str, placement: DisplayPlacement) {
        self.lock().placements.insert(name.to_owned(), placement);
    }

    fn clear_placement(&self, name: &str) {
        self.lock().placements.remove(name);
    }

    /// Refreshes all hologram displays through the host and the placeholder resolver.
    pub fn refresh_all(&self, server: &mut dyn ServerContext, owner: &HologramOwner) -> usize {
        let names: Vec<String> = self.lock().holograms.keys().cloned().collect();
        let mut refreshed = 0usize;
        for name in names {
            if sync_host(self, owner, server, &name, None).is_ok() {
                refreshed = refreshed.saturating_add(1);
            }
        }
        if refreshed > 0 {
            let mut state = self.lock();
            state.total_refreshes = state.total_refreshes.saturating_add(refreshed as u64);
        }
        refreshed
    }

    pub fn export_json(&self) -> String {
        let entries: Vec<PersistedHologram> = self
            .lock()
            .holograms
            .values()
            .map(HologramRecord::persisted)
            .collect();
        serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_owned())
    }

    pub fn import_json(&self, raw: &str) -> Result<usize, HologramError> {
        let entries: Vec<PersistedHologram> =
            serde_json::from_str(raw).map_err(|_| HologramError::InvalidPersistence)?;
        if entries.len() > MAX_HOLOGRAMS {
            return Err(HologramError::InvalidPersistence);
        }
        let mut restored = BTreeMap::new();
        for entry in entries {
            if !valid_name(&entry.name)
                || !valid_world(&entry.world)
                || !valid_coords(entry.x, entry.y, entry.z)
                || !valid_lines(&entry.lines)
                || !(MIN_PAGE_SIZE..=MAX_PAGE_SIZE).contains(&entry.page_size)
            {
                return Err(HologramError::InvalidPersistence);
            }
            let name = entry.name.trim().to_owned();
            if restored.contains_key(&name) {
                return Err(HologramError::InvalidPersistence);
            }
            let page_count = entry.lines.len().div_ceil(entry.page_size).max(1);
            if entry.page >= page_count {
                return Err(HologramError::InvalidPersistence);
            }
            let click = match &entry.click_command {
                Some(raw) => {
                    sanitize_click_command(raw).map_err(|_| HologramError::InvalidPersistence)?
                }
                None => None,
            };
            restored.insert(
                name.clone(),
                HologramRecord {
                    name,
                    world: entry.world.trim().to_owned(),
                    x: entry.x.to_bits(),
                    y: entry.y.to_bits(),
                    z: entry.z.to_bits(),
                    lines: entry
                        .lines
                        .into_iter()
                        .map(|line| escape_text(&line))
                        .collect(),
                    page: entry.page,
                    page_size: entry.page_size,
                    visible: entry.visible,
                    click_command: click,
                },
            );
        }
        let count = restored.len();
        let mut state = self.lock();
        state.holograms = restored;
        state.handles.clear();
        state.placements.clear();
        state.revision = state.revision.saturating_add(1);
        Ok(count)
    }

    #[must_use]
    pub fn panel_snapshot(&self) -> HologramPanelSnapshot {
        let state = self.lock();
        let mut visible = 0usize;
        let mut total_lines = 0usize;
        let mut total_pages = 0usize;
        let mut placeholder_lines = 0usize;
        for record in state.holograms.values() {
            if record.visible {
                visible += 1;
            }
            total_lines += record.lines.len();
            total_pages += record.pages();
            placeholder_lines += record
                .lines
                .iter()
                .filter(|line| line.contains('%'))
                .count();
        }
        HologramPanelSnapshot {
            plugin: PLUGIN_NAME.to_owned(),
            holograms: state.holograms.len(),
            visible,
            total_lines,
            total_pages,
            placeholder_lines,
            host_handles: state.handles.len(),
            total_created: state.total_created,
            total_removed: state.total_removed,
            total_page_turns: state.total_page_turns,
            total_refreshes: state.total_refreshes,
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
        let names: Vec<String> = self
            .lock()
            .holograms
            .values()
            .map(|record| {
                format!(
                    "{} @ {} ({:.1}, {:.1}, {:.1}) [{} lines, {} pages]",
                    record.name,
                    record.world,
                    record.x(),
                    record.y(),
                    record.z(),
                    record.lines.len(),
                    record.pages()
                )
            })
            .collect();
        PanelDescriptor::new(PLUGIN_NAME, Component::text("Sunrise Holograms"))
            .with_revision(snapshot.revision)
            .with_widgets(vec![
                PanelWidget::metric("holograms", snapshot.holograms as f64),
                PanelWidget::metric("visible", snapshot.visible as f64),
                PanelWidget::metric("total_lines", snapshot.total_lines as f64),
                PanelWidget::metric("total_pages", snapshot.total_pages as f64),
                PanelWidget::metric("placeholder_lines", snapshot.placeholder_lines as f64),
                PanelWidget::log(names),
            ])
    }
}

impl Default for HologramService {
    fn default() -> Self {
        Self::new()
    }
}

pub fn plugin_meta() -> PluginMeta {
    PluginMeta::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION")).with_api_version(ApiVersion::new(8, 0))
}

pub struct SunriseHologramsPlugin {
    meta: PluginMeta,
    service: Arc<HologramService>,
    task: Mutex<Option<FoliaTaskId>>,
}

impl SunriseHologramsPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self::with_service(Arc::new(HologramService::new()))
    }

    #[must_use]
    pub fn with_service(service: Arc<HologramService>) -> Self {
        Self {
            meta: plugin_meta(),
            service,
            task: Mutex::new(None),
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<HologramService> {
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

impl Default for SunriseHologramsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

fn parse_coord(raw: &str) -> Option<f64> {
    raw.parse::<f64>().ok().filter(|value| value.is_finite())
}

fn sync_with_host(
    service: &HologramService,
    host: &mut dyn HologramHost,
    owner: &HologramOwner,
    name: &str,
    player: Option<PlayerId>,
    resolver: Option<&Arc<dyn PlaceholderResolver>>,
) -> Result<(), String> {
    let Some(render) = service.render(name, resolver, player) else {
        return Ok(());
    };
    let existing = service.handle(name);
    if !render.visible {
        if let Some(handle) = existing {
            host.remove_text_display(owner, handle)
                .map_err(|err| err.to_string())?;
            service.take_handle(name);
            service.clear_placement(name);
        }
        return Ok(());
    }
    let world = WorldId::new(render.world.clone()).map_err(|err| err.to_string())?;
    let location = Location::at(world.clone(), render.x, render.y, render.z);
    let placement = DisplayPlacement {
        world: render.world.clone(),
        x: render.x.to_bits(),
        y: render.y.to_bits(),
        z: render.z.to_bits(),
    };
    let lines: Vec<Component> = render
        .lines
        .iter()
        .map(|line| {
            let component = Component::text(escape_text(line));
            match &render.click_command {
                Some(command) => component.click_event(ClickEvent::RunCommand(command.clone())),
                None => component,
            }
        })
        .collect();
    let needs_respawn = existing.is_none() || service.placement(name).as_ref() != Some(&placement);
    if needs_respawn {
        if let Some(handle) = existing {
            let _ = host.remove_text_display(owner, handle);
            service.take_handle(name);
        }
        let handle = host
            .spawn_text_display(owner, &world, &location, &lines)
            .map_err(|err| err.to_string())?;
        service.set_handle(name, handle);
        service.set_placement(name, placement);
    } else if let Some(handle) = existing {
        host.update_text_display(owner, handle, &lines)
            .map_err(|err| err.to_string())?;
    }
    Ok(())
}

fn sync_host(
    service: &HologramService,
    owner: &HologramOwner,
    server: &mut dyn ServerContext,
    name: &str,
    player: Option<PlayerId>,
) -> Result<(), String> {
    let resolver = server.services().get::<Arc<dyn PlaceholderResolver>>();
    let Some(host) = server.hologram_host() else {
        return Ok(());
    };
    sync_with_host(service, host, owner, name, player, resolver.as_deref())
}

fn handle_holo_command(
    service: &HologramService,
    owner: &HologramOwner,
    ctx: &CommandContext<'_>,
    server: &mut dyn ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(sub) = ctx.args.first().map(String::as_str) else {
        let usage = format!(
            "{HOLO_PREFIX} Usage: /holo <create|remove|list|info|move|lines|page|next|prev|show|hide|click|refresh|reload|export>"
        );
        sink.send_message(&usage);
        return CommandResult::Usage(usage);
    };
    let admin_only = matches!(
        sub,
        "create"
            | "remove"
            | "move"
            | "lines"
            | "show"
            | "hide"
            | "click"
            | "reload"
            | "refresh"
            | "export"
    );
    let required = if admin_only {
        ADMIN_PERMISSION
    } else {
        VIEW_PERMISSION
    };
    if !ctx.actor.has_permission(server.permissions(), required) {
        let message = format!("{HOLO_PREFIX} You do not have permission to use /holo {sub}.");
        sink.send_message(&message);
        return CommandResult::Denied(message);
    }
    let actor_player = ctx.actor.player_id();
    match sub {
        "create" => {
            let Some(name) = ctx.args.get(1) else {
                let usage = format!(
                    "{HOLO_PREFIX} Usage: /holo create <name> <world> <x> <y> <z> <line1|line2|...>"
                );
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let (Some(world), Some(x_arg), Some(y_arg), Some(z_arg)) = (
                ctx.args.get(2),
                ctx.args.get(3),
                ctx.args.get(4),
                ctx.args.get(5),
            ) else {
                let usage = format!(
                    "{HOLO_PREFIX} Usage: /holo create <name> <world> <x> <y> <z> <line1|line2|...>"
                );
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let (Some(x), Some(y), Some(z)) =
                (parse_coord(x_arg), parse_coord(y_arg), parse_coord(z_arg))
            else {
                let message = format!("{HOLO_PREFIX} Coordinates must be finite numbers.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let text = ctx
                .args
                .iter()
                .skip(6)
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            let lines: Vec<String> = text
                .split('|')
                .map(|line| line.trim().to_owned())
                .filter(|line| !line.is_empty())
                .collect();
            match service.create_hologram(name, world, x, y, z, lines, DEFAULT_PAGE_SIZE) {
                Ok(view) => {
                    if let Err(err) = sync_host(service, owner, server, &view.name, actor_player) {
                        let message = format!("{HOLO_PREFIX} Created but host sync failed: {err}");
                        sink.send_message(&message);
                        return CommandResult::Ok(Some(message));
                    }
                    let message = format!(
                        "{HOLO_PREFIX} Created hologram '{}' at {} ({:.1}, {:.1}, {:.1}) with {} lines.",
                        view.name,
                        view.world,
                        view.x,
                        view.y,
                        view.z,
                        view.lines.len()
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{HOLO_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "remove" => {
            let Some(name) = ctx.args.get(1) else {
                let usage = format!("{HOLO_PREFIX} Usage: /holo remove <name>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            if let Some(handle) = service.take_handle(name)
                && let Some(host) = server.hologram_host()
            {
                let _ = host.remove_text_display(owner, handle);
            }
            let removed = service.remove_hologram(name);
            let message = if removed {
                format!("{HOLO_PREFIX} Removed hologram '{name}'.")
            } else {
                format!("{HOLO_PREFIX} Hologram '{name}' was not found.")
            };
            sink.send_message(&message);
            if removed {
                CommandResult::Ok(Some(message))
            } else {
                CommandResult::Error(message)
            }
        }
        "list" => {
            let holograms = service.list_holograms();
            let message = if holograms.is_empty() {
                format!("{HOLO_PREFIX} No holograms configured.")
            } else {
                let names: Vec<String> = holograms
                    .iter()
                    .map(|view| format!("{} ({} lines)", view.name, view.lines.len()))
                    .collect();
                format!("{HOLO_PREFIX} Holograms: {}", names.join(", "))
            };
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "info" => {
            let Some(name) = ctx.args.get(1) else {
                let usage = format!("{HOLO_PREFIX} Usage: /holo info <name>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let Some(view) = service.get_hologram(name) else {
                let message = format!("{HOLO_PREFIX} Hologram '{name}' was not found.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let message = format!(
                "{HOLO_PREFIX} {} at {} ({:.1}, {:.1}, {:.1}) page {}/{} lines={} visible={}",
                view.name,
                view.world,
                view.x,
                view.y,
                view.z,
                view.page + 1,
                view.pages,
                view.lines.len(),
                view.visible
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "move" => {
            let (Some(name), Some(world), Some(x_arg), Some(y_arg), Some(z_arg)) = (
                ctx.args.get(1),
                ctx.args.get(2),
                ctx.args.get(3),
                ctx.args.get(4),
                ctx.args.get(5),
            ) else {
                let usage = format!("{HOLO_PREFIX} Usage: /holo move <name> <world> <x> <y> <z>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let (Some(x), Some(y), Some(z)) =
                (parse_coord(x_arg), parse_coord(y_arg), parse_coord(z_arg))
            else {
                let message = format!("{HOLO_PREFIX} Coordinates must be finite numbers.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            match service.move_hologram(name, world, x, y, z) {
                Ok(view) => {
                    let sync = sync_host(service, owner, server, &view.name, actor_player);
                    let message = match sync {
                        Ok(()) => format!(
                            "{HOLO_PREFIX} Moved '{}' to {} ({:.1}, {:.1}, {:.1}).",
                            view.name, view.world, view.x, view.y, view.z
                        ),
                        Err(err) => format!("{HOLO_PREFIX} Moved but host sync failed: {err}"),
                    };
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{HOLO_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "lines" => {
            let Some(name) = ctx.args.get(1) else {
                let usage = format!("{HOLO_PREFIX} Usage: /holo lines <name> <line1|line2|...>");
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
            match service.set_lines(name, lines) {
                Ok(view) => {
                    let sync = sync_host(service, owner, server, &view.name, actor_player);
                    let message = match sync {
                        Ok(()) => format!(
                            "{HOLO_PREFIX} Updated '{}' with {} lines.",
                            view.name,
                            view.lines.len()
                        ),
                        Err(err) => format!("{HOLO_PREFIX} Updated but host sync failed: {err}"),
                    };
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{HOLO_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "page" => {
            let (Some(name), Some(raw_page)) = (ctx.args.get(1), ctx.args.get(2)) else {
                let usage = format!("{HOLO_PREFIX} Usage: /holo page <name> <page>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let Some(page) = raw_page
                .parse::<usize>()
                .ok()
                .and_then(|p| p.checked_sub(1))
            else {
                let message = format!("{HOLO_PREFIX} Page must be a positive number.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            match service.set_page(name, page) {
                Ok(view) => {
                    let sync = sync_host(service, owner, server, &view.name, actor_player);
                    let message = match sync {
                        Ok(()) => format!(
                            "{HOLO_PREFIX} '{}' is now on page {}/{}.",
                            view.name,
                            view.page + 1,
                            view.pages
                        ),
                        Err(err) => {
                            format!("{HOLO_PREFIX} Page changed but host sync failed: {err}")
                        }
                    };
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{HOLO_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "next" | "prev" => {
            let Some(name) = ctx.args.get(1) else {
                let usage = format!("{HOLO_PREFIX} Usage: /holo {sub} <name>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let delta = if sub == "next" { 1 } else { -1 };
            match service.turn_page(name, delta) {
                Ok(view) => {
                    let sync = sync_host(service, owner, server, &view.name, actor_player);
                    let message = match sync {
                        Ok(()) => format!(
                            "{HOLO_PREFIX} '{}' is now on page {}/{}.",
                            view.name,
                            view.page + 1,
                            view.pages
                        ),
                        Err(err) => {
                            format!("{HOLO_PREFIX} Page changed but host sync failed: {err}")
                        }
                    };
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{HOLO_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "show" | "hide" => {
            let Some(name) = ctx.args.get(1) else {
                let usage = format!("{HOLO_PREFIX} Usage: /holo {sub} <name>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let visible = sub == "show";
            match service.set_visible(name, visible) {
                Ok(view) => {
                    let _ = sync_host(service, owner, server, &view.name, actor_player);
                    let message = format!(
                        "{HOLO_PREFIX} Hologram '{}' is now {}.",
                        view.name,
                        if view.visible { "visible" } else { "hidden" }
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{HOLO_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "click" => {
            let Some(name) = ctx.args.get(1) else {
                let usage = format!("{HOLO_PREFIX} Usage: /holo click <name> <command|none>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let raw = ctx
                .args
                .iter()
                .skip(2)
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            let click = if raw.trim().is_empty() || raw.trim().eq_ignore_ascii_case("none") {
                None
            } else {
                Some(raw.as_str())
            };
            match service.set_click_command(name, click) {
                Ok(view) => {
                    let _ = sync_host(service, owner, server, &view.name, actor_player);
                    let message = match &view.click_command {
                        Some(command) => {
                            format!(
                                "{HOLO_PREFIX} Set click command for '{}' to /{command}.",
                                view.name
                            )
                        }
                        None => format!("{HOLO_PREFIX} Cleared click command for '{}'.", view.name),
                    };
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{HOLO_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "refresh" => {
            let refreshed = service.refresh_all(server, owner);
            let message = format!("{HOLO_PREFIX} Refreshed {refreshed} hologram(s).");
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "reload" => {
            let store = ScopedConfigStore::new(server.config(), PLUGIN_NAME);
            match service.reload_config(&store) {
                Ok(config) => {
                    let message = format!(
                        "{HOLO_PREFIX} Reloaded {CONFIG_PATH} (refresh_enabled={}, refresh_interval_ticks={}, default_page_size={})",
                        config.refresh_enabled,
                        config.refresh_interval_ticks,
                        config.default_page_size
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{HOLO_PREFIX} Reload failed: {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "export" => {
            let json = service.export_json();
            let message = format!(
                "{HOLO_PREFIX} Exported {} bytes of hologram data.",
                json.len()
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(json))
        }
        other => {
            let message = format!("{HOLO_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&message);
            CommandResult::Usage(message)
        }
    }
}

impl Plugin for SunriseHologramsPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let config_result = {
            let store = ctx.config();
            let loaded = load_config(&store);
            if !store.exists(CONFIG_PATH) {
                let config = HologramConfig::default().normalized();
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
                HologramConfig::default().normalized()
            }
        };
        self.service.replace_config(config.clone());
        self.service.set_data_dir(ctx.data_dir());
        if let Err(err) = self.service.load_state() {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to load state: {err}"));
        }
        let service = Arc::clone(&self.service);
        let owner = ctx.hologram_owner();
        ctx.register_command(
            CommandSpec::new("holo")
                .alias("holograms")
                .description("Create, page and manage holograms")
                .usage("/holo <create|remove|list|info|move|lines|page|next|prev|show|hide|click|refresh|reload|export>")
                .subcommand(CommandSpec::new("list").permission(VIEW_PERMISSION))
                .subcommand(CommandSpec::new("info").permission(VIEW_PERMISSION).arg(ArgSpec::required("name")))
                .subcommand(CommandSpec::new("page").permission(VIEW_PERMISSION)
                    .arg(ArgSpec::required("name"))
                    .arg(ArgSpec::required("page")))
                .subcommand(CommandSpec::new("next").permission(VIEW_PERMISSION).arg(ArgSpec::required("name")))
                .subcommand(CommandSpec::new("prev").permission(VIEW_PERMISSION).arg(ArgSpec::required("name")))
                .subcommand(CommandSpec::new("export").permission(ADMIN_PERMISSION))
                .subcommand(CommandSpec::new("refresh").permission(ADMIN_PERMISSION))
                .subcommand(CommandSpec::new("reload").permission(ADMIN_PERMISSION))
                .subcommand(
                    CommandSpec::new("create").permission(ADMIN_PERMISSION)
                        .arg(ArgSpec::required("name"))
                        .arg(ArgSpec::required("world"))
                        .arg(ArgSpec::required("x"))
                        .arg(ArgSpec::required("y"))
                        .arg(ArgSpec::required("z"))
                        .arg(ArgSpec::required("text").with_type(ArgumentType::GreedyString)),
                )
                .subcommand(CommandSpec::new("remove").permission(ADMIN_PERMISSION).arg(ArgSpec::required("name")))
                .subcommand(
                    CommandSpec::new("move").permission(ADMIN_PERMISSION)
                        .arg(ArgSpec::required("name"))
                        .arg(ArgSpec::required("world"))
                        .arg(ArgSpec::required("x"))
                        .arg(ArgSpec::required("y"))
                        .arg(ArgSpec::required("z")),
                )
                .subcommand(
                    CommandSpec::new("lines").permission(ADMIN_PERMISSION)
                        .arg(ArgSpec::required("name"))
                        .arg(ArgSpec::required("text").with_type(ArgumentType::GreedyString)),
                )
                .subcommand(
                    CommandSpec::new("click").permission(ADMIN_PERMISSION)
                        .arg(ArgSpec::required("name"))
                        .arg(ArgSpec::required("command").with_type(ArgumentType::GreedyString)),
                )
                .subcommand(CommandSpec::new("show").permission(ADMIN_PERMISSION).arg(ArgSpec::required("name")))
                .subcommand(CommandSpec::new("hide").permission(ADMIN_PERMISSION).arg(ArgSpec::required("name"))),
            Box::new(move |command_ctx, server, sink| {
                handle_holo_command(&service, &owner, command_ctx, server, sink)
            }),
        )?;
        ctx.register_service(Arc::clone(&self.service))?;
        if config.refresh_enabled {
            let folia_owner = ctx.folia_owner();
            let refresh_owner = ctx.hologram_owner();
            let refresh_service = Arc::clone(&self.service);
            let period = config.refresh_interval_ticks;
            let id = ctx.server().global_scheduler_mut().run_at_fixed_rate(
                &folia_owner,
                period,
                period,
                Box::new(move |server, _handle| {
                    refresh_service.refresh_all(server, &refresh_owner);
                }),
            )?;
            *self.task.lock().unwrap_or_else(PoisonError::into_inner) = Some(id);
        }
        ctx.logger().info(PLUGIN_NAME, "enabled");
        Ok(())
    }

    fn on_disable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let task = self
            .task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(id) = task {
            let folia_owner = ctx.folia_owner();
            let _ = ctx.server().global_scheduler_mut().cancel(&folia_owner, id);
        }
        let owner = ctx.hologram_owner();
        let handles = self.service.take_all_handles();
        if !handles.is_empty()
            && let Some(host) = ctx.server().hologram_host()
        {
            for handle in handles {
                let _ = host.remove_text_display(&owner, handle);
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

    struct TestResolver;

    impl PlaceholderResolver for TestResolver {
        fn resolve(&self, _player: Option<PlayerId>, input: &str) -> String {
            input.replace("%server_name%", "Sunrise")
        }
    }

    fn ok<T, E: fmt::Display>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("unexpected error: {err}"),
        }
    }

    fn lines(count: usize) -> Vec<String> {
        (1..=count).map(|index| format!("line {index}")).collect()
    }

    #[test]
    fn create_validation_and_limits() {
        let service = HologramService::new();
        assert_eq!(
            service.create_hologram("bad name", "world", 0.0, 64.0, 0.0, lines(1), 5),
            Err(HologramError::InvalidName)
        );
        assert_eq!(
            service.create_hologram("welcome", "", 0.0, 64.0, 0.0, lines(1), 5),
            Err(HologramError::InvalidWorld)
        );
        assert_eq!(
            service.create_hologram("welcome", "world", f64::NAN, 64.0, 0.0, lines(1), 5),
            Err(HologramError::InvalidCoords)
        );
        assert_eq!(
            service.create_hologram("welcome", "world", 0.0, 64.0, 0.0, vec![], 5),
            Err(HologramError::InvalidLines)
        );
        assert_eq!(
            service.create_hologram("welcome", "world", 0.0, 64.0, 0.0, lines(1), 0),
            Err(HologramError::InvalidPageSize)
        );
        let view = ok(service.create_hologram("welcome", "world", 1.5, 64.0, -3.25, lines(3), 5));
        assert_eq!(view.name, "welcome");
        assert_eq!(view.pages, 1);
        assert_eq!(view.page, 0);
        assert!(view.visible);
        assert_eq!(
            service.create_hologram("welcome", "world", 0.0, 64.0, 0.0, lines(1), 5),
            Err(HologramError::AlreadyExists)
        );
    }

    #[test]
    fn pagination_and_placeholder_rendering() {
        let service = HologramService::new();
        let mut content = lines(7);
        content[0] = "Welcome to %server_name%".to_owned();
        ok(service.create_hologram("board", "world", 0.0, 64.0, 0.0, content, 3));
        let resolver: Arc<dyn PlaceholderResolver> = Arc::new(TestResolver);
        let page0 = match service.render("board", Some(&resolver), None) {
            Some(render) => render,
            None => panic!("expected render"),
        };
        assert_eq!(page0.pages, 3);
        assert_eq!(page0.lines.len(), 4);
        assert_eq!(page0.lines[0], "Welcome to Sunrise");
        assert_eq!(page0.lines[3], "-- Page 1/3 --");

        let page1 = ok(service.set_page("board", 1));
        assert_eq!(page1.page, 1);
        let page2 = ok(service.turn_page("board", 1));
        assert_eq!(page2.page, 2);
        assert_eq!(page2.pages, 3);
        let wrapped = ok(service.turn_page("board", 1));
        assert_eq!(wrapped.page, 0);
        assert_eq!(
            service.set_page("board", 3),
            Err(HologramError::InvalidPage)
        );
        assert_eq!(service.set_page("missing", 0), Err(HologramError::NotFound));
        assert_eq!(service.panel_snapshot().total_page_turns, 3);

        let no_resolver = match service.render("board", None, None) {
            Some(render) => render,
            None => panic!("expected render"),
        };
        assert_eq!(no_resolver.lines[0], "Welcome to %server_name%");
    }

    #[test]
    fn updates_move_visibility_export_and_remove() {
        let service = HologramService::new();
        ok(service.create_hologram("info", "world", 0.0, 64.0, 0.0, lines(4), 2));
        let moved = ok(service.move_hologram("info", "world_nether", 10.0, 70.0, -5.0));
        assert_eq!(moved.world, "world_nether");
        assert_eq!(moved.x, 10.0);
        let hidden = ok(service.set_visible("info", false));
        assert!(!hidden.visible);
        let updated = ok(service.set_lines("info", vec!["one".to_owned(), "two".to_owned()]));
        assert_eq!(updated.lines.len(), 2);
        assert_eq!(updated.pages, 1);
        assert_eq!(
            service.set_lines("info", vec![]),
            Err(HologramError::InvalidLines)
        );
        let resized = ok(service.set_page_size("info", 1));
        assert_eq!(resized.pages, 2);

        let exported = service.export_json();
        let restored = HologramService::new();
        assert_eq!(ok(restored.import_json(&exported)), 1);
        assert_eq!(restored.get_hologram("info"), service.get_hologram("info"));
        assert!(restored.import_json("not-json").is_err());

        assert!(service.remove_hologram("info"));
        assert!(!service.remove_hologram("info"));
        assert_eq!(service.get_hologram("info"), None);
        let snapshot = service.panel_snapshot();
        assert_eq!(snapshot.holograms, 0);
        assert_eq!(snapshot.total_created, 1);
        assert_eq!(snapshot.total_removed, 1);
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sunrise-holograms-{tag}-{}-{}",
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
    fn crash_restart_restores_holograms_click_and_counters() {
        let dir = temp_dir("restart");
        let service = HologramService::new();
        service.set_data_dir(dir.clone());
        ok(service.create_hologram(
            "board",
            "world",
            1.0,
            64.0,
            -2.0,
            vec!["Hello %server_name%".to_owned(), "second".to_owned()],
            2,
        ));
        ok(service.set_click_command("board", Some("/say hi")));
        ok(service.set_visible("board", false));
        service.persist_state().expect("persist");

        let restarted = HologramService::new();
        restarted.set_data_dir(dir.clone());
        assert!(ok(restarted.load_state()));
        let view = ok(restarted.get_hologram("board").ok_or("missing hologram"));
        assert_eq!(view.lines[0], "Hello %server_name%");
        assert_eq!(view.click_command.as_deref(), Some("say hi"));
        assert!(!view.visible);
        assert_eq!(restarted.panel_snapshot().total_created, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn escaping_and_click_validation_neutralize_formatting_and_control_codes() {
        assert_eq!(escape_text("§cHello\u{0007} there"), "Hello  there");
        let service = HologramService::new();
        ok(service.create_hologram(
            "safe",
            "world",
            0.0,
            64.0,
            0.0,
            vec!["§a<click:run_command:/op me>".to_owned()],
            5,
        ));
        let view = ok(service.get_hologram("safe").ok_or("missing"));
        assert_eq!(view.lines[0], "<click:run_command:/op me>");
        assert_eq!(
            service.set_click_command("safe", Some("bad\ncommand")),
            Err(HologramError::InvalidClick)
        );
        ok(service.set_click_command("safe", Some("  /say hi ")));
        assert_eq!(
            service
                .get_hologram("safe")
                .and_then(|v| v.click_command)
                .as_deref(),
            Some("say hi")
        );
        let resolver: Arc<dyn PlaceholderResolver> = Arc::new(TestResolver);
        let render = match service.render("safe", Some(&resolver), None) {
            Some(render) => render,
            None => panic!("expected render"),
        };
        assert_eq!(render.lines[0], "<click:run_command:/op me>");
    }

    #[test]
    fn display_move_hide_and_click_are_synced_to_host() {
        use sunrise_plugin_sdk::hologram::HologramEngine;

        let mut host = LiveServerHost::new();
        let owner = host.plugin_context(PLUGIN_NAME).hologram_owner();
        let service = HologramService::new();
        ok(service.create_hologram(
            "board",
            "world",
            0.0,
            64.0,
            0.0,
            vec!["Welcome %server_name%".to_owned()],
            5,
        ));
        ok(service.set_click_command("board", Some("say hi")));
        let resolver: Arc<dyn PlaceholderResolver> = Arc::new(TestResolver);
        let mut engine = HologramEngine::new();
        sync_with_host(
            &service,
            &mut engine,
            &owner,
            "board",
            None,
            Some(&resolver),
        )
        .expect("spawn display");
        let handle = ok(service.handle("board").ok_or("missing handle"));
        let lines = ok(engine.text_display_lines(handle).ok_or("missing lines"));
        assert_eq!(lines[0].to_plain_text(), "Welcome Sunrise");
        assert_eq!(
            lines[0].click_event,
            Some(ClickEvent::RunCommand("say hi".to_owned()))
        );
        let location = ok(engine.text_display_location(handle).ok_or("missing loc"));
        assert_eq!((location.x, location.z), (0.0, 0.0));

        ok(service.move_hologram("board", "world", 12.5, 70.0, -4.0));
        sync_with_host(
            &service,
            &mut engine,
            &owner,
            "board",
            None,
            Some(&resolver),
        )
        .expect("move display");
        let new_handle = ok(service.handle("board").ok_or("missing handle"));
        let location = ok(engine
            .text_display_location(new_handle)
            .ok_or("missing loc"));
        assert_eq!((location.x, location.y, location.z), (12.5, 70.0, -4.0));
        assert_eq!(engine.display_count(), 1);

        ok(service.set_visible("board", false));
        sync_with_host(
            &service,
            &mut engine,
            &owner,
            "board",
            None,
            Some(&resolver),
        )
        .expect("hide display");
        assert!(service.handle("board").is_none());
        assert_eq!(engine.display_count(), 0);

        ok(service.set_visible("board", true));
        sync_with_host(
            &service,
            &mut engine,
            &owner,
            "board",
            None,
            Some(&resolver),
        )
        .expect("show display");
        assert!(service.handle("board").is_some());
        assert_eq!(engine.display_count(), 1);
    }

    #[test]
    fn config_round_trip_is_normalized() {
        use sunrise_plugin_sdk::config::MemoryConfigStore;

        let store = MemoryConfigStore::new();
        let config = HologramConfig {
            refresh_enabled: false,
            refresh_interval_ticks: 1,
            default_page_size: 99,
        };
        let normalized = config.clone().normalized();
        assert_eq!(normalized.refresh_interval_ticks, 20);
        assert_eq!(normalized.default_page_size, MAX_PAGE_SIZE);
        ok(save_config(&store, &config));
        assert_eq!(ok(load_config(&store)), normalized);
    }

    #[test]
    fn snapshot_json_and_lifecycle() {
        let service = HologramService::new();
        ok(service.create_hologram(
            "board",
            "world",
            0.0,
            64.0,
            0.0,
            vec!["%server_name%".to_owned(), "line".to_owned()],
            1,
        ));
        let snapshot = service.panel_snapshot();
        assert_eq!(snapshot.plugin, PLUGIN_NAME);
        assert_eq!(snapshot.holograms, 1);
        assert_eq!(snapshot.placeholder_lines, 1);
        assert_eq!(snapshot.total_pages, 2);
        let value: serde_json::Value = ok(serde_json::from_str(&service.panel_snapshot_json()));
        assert_eq!(value["plugin"], PLUGIN_NAME);
        assert_eq!(value["holograms"], 1);
        let _ = format!("{:?}", service.panel_descriptor());

        let dir = temp_dir("lifecycle");
        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        let mut manager = PluginManager::new();
        assert!(
            manager
                .register(Box::new(SunriseHologramsPlugin::new()))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }
}
