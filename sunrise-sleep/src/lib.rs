#![forbid(unsafe_code)]
//! `sunrise-sleep`: configurable night-skip percentage with world filtering, AFK exclusion and broadcasts.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::config::{ConfigStore, ScopedConfigStore};
use sunrise_plugin_sdk::environment::WeatherState;
use sunrise_plugin_sdk::error::SdkResult;
use sunrise_plugin_sdk::event::EventPriority;
use sunrise_plugin_sdk::events::entity::CreatureSpawnEvent;
use sunrise_plugin_sdk::events::player::{
    InteractAction, PlayerGameModeChangeEvent, PlayerInteractEvent, PlayerJoinEvent,
    PlayerMoveEvent, PlayerQuitEvent,
};
use sunrise_plugin_sdk::feedback::{BossBar, BossBarColor, BossBarStyle};
use sunrise_plugin_sdk::folia::FoliaTaskId;
use sunrise_plugin_sdk::identity::{PlayerId, WorldId};
use sunrise_plugin_sdk::pdc::NamespacedKey;
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext, ServerContext};
use sunrise_plugin_sdk::world_services::GameMode;

mod storage;
use crate::storage::{atomic_write, confined_read_path, confined_write_path};

pub const PLUGIN_NAME: &str = "sunrise-sleep";
pub const ADMIN_PERMISSION: &str = "sunrise.sleep.admin";
pub const CONFIG_PATH: &str = "sleep.toml";
pub const STATE_FILE: &str = "sleep-state.json";
const STATE_VERSION: u32 = 1;
pub const SLEEP_PREFIX: &str = "[Sleep]";
pub const DEFAULT_PERCENTAGE: u8 = 50;
pub const MAX_MESSAGE_LEN: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SleepConfig {
    pub percentage: u8,
    pub allowed_worlds: Vec<String>,
    pub afk_excluded: bool,
    pub broadcast_message: String,
    pub per_world: BTreeMap<String, WorldSleepOverride>,
    pub smooth_night_skip: bool,
    pub night_step_ticks: i64,
    pub skip_weather: bool,
    pub progress_display: String,
    pub prevent_phantoms: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorldSleepOverride {
    pub percentage: Option<u8>,
    pub afk_excluded: Option<bool>,
    pub enabled: Option<bool>,
}

impl Default for SleepConfig {
    fn default() -> Self {
        Self {
            percentage: DEFAULT_PERCENTAGE,
            allowed_worlds: vec!["*".to_owned()],
            afk_excluded: true,
            broadcast_message:
                "{sleeping}/{eligible} players are sleeping in {world}; skipping the night."
                    .to_owned(),
            per_world: BTreeMap::new(),
            smooth_night_skip: true,
            night_step_ticks: 200,
            skip_weather: true,
            progress_display: "actionbar".to_owned(),
            prevent_phantoms: true,
        }
    }
}

impl SleepConfig {
    pub fn validate(&self) -> Result<(), SleepError> {
        if self.percentage == 0 || self.percentage > 100 {
            return Err(SleepError::InvalidPercentage);
        }
        if self.allowed_worlds.is_empty()
            || self.allowed_worlds.iter().any(|world| !valid_world(world))
        {
            return Err(SleepError::InvalidWorlds);
        }
        if self.broadcast_message.trim().is_empty()
            || self.broadcast_message.len() > MAX_MESSAGE_LEN
            || self.broadcast_message.chars().any(char::is_control)
        {
            return Err(SleepError::InvalidMessage);
        }
        if !matches!(
            self.progress_display.as_str(),
            "actionbar" | "bossbar" | "none"
        ) {
            return Err(SleepError::InvalidDisplay);
        }
        if !(1..=1_000).contains(&self.night_step_ticks) {
            return Err(SleepError::InvalidNightStep);
        }
        for (world, override_cfg) in &self.per_world {
            if !valid_world(world) {
                return Err(SleepError::InvalidWorldOverride);
            }
            if override_cfg
                .percentage
                .is_some_and(|percentage| percentage == 0 || percentage > 100)
            {
                return Err(SleepError::InvalidWorldOverride);
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn world_allowed(&self, world: &str) -> bool {
        let base = self
            .allowed_worlds
            .iter()
            .any(|allowed| allowed == "*" || allowed.eq_ignore_ascii_case(world));
        base && self
            .per_world
            .get(world)
            .and_then(|entry| entry.enabled)
            .unwrap_or(true)
    }

    #[must_use]
    pub fn effective_percentage(&self, world: &str) -> u8 {
        self.per_world
            .get(world)
            .and_then(|entry| entry.percentage)
            .unwrap_or(self.percentage)
    }

    #[must_use]
    pub fn effective_afk_excluded(&self, world: &str) -> bool {
        self.per_world
            .get(world)
            .and_then(|entry| entry.afk_excluded)
            .unwrap_or(self.afk_excluded)
    }
}

pub fn load_config(store: &dyn ConfigStore) -> SdkResult<SleepConfig> {
    match store.load_raw(CONFIG_PATH)? {
        Some(raw) => toml::from_str::<SleepConfig>(&raw).map_err(|err| {
            sunrise_plugin_sdk::error::SdkError::ConfigError(format!(
                "invalid {CONFIG_PATH}: {err}"
            ))
        }),
        None => Ok(SleepConfig::default()),
    }
}

pub fn save_config(store: &dyn ConfigStore, config: &SleepConfig) -> SdkResult<()> {
    let raw = toml::to_string(config).map_err(|err| {
        sunrise_plugin_sdk::error::SdkError::ConfigError(format!(
            "failed to render {CONFIG_PATH}: {err}"
        ))
    })?;
    store.save_raw(CONFIG_PATH, &raw)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SleepError {
    InvalidPercentage,
    InvalidWorlds,
    InvalidMessage,
    InvalidWorld,
    InvalidDisplay,
    InvalidNightStep,
    InvalidWorldOverride,
}

impl fmt::Display for SleepError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPercentage => f.write_str("sleep percentage must be between 1 and 100"),
            Self::InvalidWorlds => f.write_str("at least one valid allowed world is required"),
            Self::InvalidMessage => {
                f.write_str("broadcast message must be 1-256 single-line characters")
            }
            Self::InvalidWorld => f.write_str("world name must be 1-64 characters"),
            Self::InvalidDisplay => {
                f.write_str("progress display must be actionbar, bossbar or none")
            }
            Self::InvalidNightStep => f.write_str("night step must be between 1 and 1000 ticks"),
            Self::InvalidWorldOverride => {
                f.write_str("per-world sleep overrides need a valid world and 1-100 percentage")
            }
        }
    }
}

impl std::error::Error for SleepError {}

fn valid_world(world: &str) -> bool {
    let trimmed = world.trim();
    !trimmed.is_empty() && trimmed.len() <= 64 && !trimmed.chars().any(char::is_control)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SleepEvaluation {
    pub world: String,
    pub allowed: bool,
    pub total_players: usize,
    pub eligible_players: usize,
    pub excluded_players: usize,
    pub sleeping_players: usize,
    pub required_players: usize,
    pub skip_night: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SkipEvent {
    pub world: String,
    pub evaluation: SleepEvaluation,
    pub message: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SleepPlayer {
    sleeping: bool,
    afk: bool,
    excluded: bool,
}

struct SleepState {
    config: SleepConfig,
    worlds: BTreeMap<String, BTreeMap<PlayerId, SleepPlayer>>,
    skipped_this_night: BTreeSet<String>,
    transitions: BTreeSet<String>,
    rest_resets: BTreeMap<PlayerId, u64>,
    total_skips: u64,
    total_broadcasts: u64,
    revision: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    total_skips: u64,
    #[serde(default)]
    total_broadcasts: u64,
    #[serde(default)]
    rest_resets: BTreeMap<PlayerId, u64>,
}

pub struct SleepService {
    state: Mutex<SleepState>,
    data_dir: Mutex<Option<PathBuf>>,
    write_lock: Arc<Mutex<()>>,
    last_written_revision: Arc<Mutex<u64>>,
}

fn format_broadcast(template: &str, evaluation: &SleepEvaluation) -> String {
    template
        .replace("{world}", &evaluation.world)
        .replace("{sleeping}", &evaluation.sleeping_players.to_string())
        .replace("{eligible}", &evaluation.eligible_players.to_string())
        .replace("{required}", &evaluation.required_players.to_string())
        .replace("{total}", &evaluation.total_players.to_string())
}

impl SleepService {
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(SleepConfig::default())
    }

    #[must_use]
    pub fn with_config(config: SleepConfig) -> Self {
        Self {
            state: Mutex::new(SleepState {
                config,
                worlds: BTreeMap::new(),
                skipped_this_night: BTreeSet::new(),
                transitions: BTreeSet::new(),
                rest_resets: BTreeMap::new(),
                total_skips: 0,
                total_broadcasts: 0,
                revision: 0,
            }),
            data_dir: Mutex::new(None),
            write_lock: Arc::new(Mutex::new(())),
            last_written_revision: Arc::new(Mutex::new(0)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, SleepState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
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
            total_skips: state.total_skips,
            total_broadcasts: state.total_broadcasts,
            rest_resets: state.rest_resets.clone(),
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
        let mut state = self.lock();
        state.total_skips = stored.total_skips;
        state.total_broadcasts = stored.total_broadcasts;
        state.rest_resets = stored.rest_resets;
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
        let bytes = serde_json::to_vec(&stored).map_err(|err| err.to_string())?;
        let path = confined_write_path(&dir, Path::new(STATE_FILE)).map_err(|e| e.to_string())?;
        atomic_write(&path, &bytes).map_err(|e| e.to_string())?;
        *self
            .last_written_revision
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = revision;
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

    pub fn reload_config(&self, store: &dyn ConfigStore) -> SdkResult<SleepConfig> {
        let config = load_config(store)?;
        self.configure(config.clone())
            .map_err(|err| sunrise_plugin_sdk::error::SdkError::ConfigError(err.to_string()))?;
        Ok(config)
    }

    pub fn persist_config(&self, store: &dyn ConfigStore) -> SdkResult<()> {
        save_config(store, &self.config())
    }

    pub fn wake_player(&self, player: PlayerId) -> Option<String> {
        let mut state = self.lock();
        for (world, players) in &mut state.worlds {
            if let Some(entry) = players.get_mut(&player) {
                if entry.sleeping {
                    entry.sleeping = false;
                    let world = world.clone();
                    state.revision = state.revision.saturating_add(1);
                    return Some(world);
                }
                return None;
            }
        }
        None
    }

    pub fn remove_player_everywhere(&self, player: PlayerId) -> bool {
        let mut state = self.lock();
        let mut removed = false;
        for players in state.worlds.values_mut() {
            if players.remove(&player).is_some() {
                removed = true;
            }
        }
        state.worlds.retain(|_, players| !players.is_empty());
        if removed {
            state.revision = state.revision.saturating_add(1);
        }
        removed
    }

    pub fn configure(&self, config: SleepConfig) -> Result<(), SleepError> {
        config.validate()?;
        let mut state = self.lock();
        state.config = config;
        state.revision = state.revision.saturating_add(1);
        Ok(())
    }

    #[must_use]
    pub fn config(&self) -> SleepConfig {
        self.lock().config.clone()
    }

    pub fn update_player(
        &self,
        world: &str,
        player: PlayerId,
        sleeping: bool,
        afk: bool,
    ) -> Result<(), SleepError> {
        if !valid_world(world) {
            return Err(SleepError::InvalidWorld);
        }
        self.update_player_state(world, player, sleeping, afk, false)
    }

    pub fn update_player_state(
        &self,
        world: &str,
        player: PlayerId,
        sleeping: bool,
        afk: bool,
        excluded: bool,
    ) -> Result<(), SleepError> {
        if !valid_world(world) {
            return Err(SleepError::InvalidWorld);
        }
        let mut state = self.lock();
        state
            .worlds
            .entry(world.trim().to_owned())
            .or_default()
            .insert(
                player,
                SleepPlayer {
                    sleeping: sleeping && !excluded,
                    afk,
                    excluded,
                },
            );
        state.revision = state.revision.saturating_add(1);
        Ok(())
    }

    pub fn remove_player(&self, world: &str, player: PlayerId) -> bool {
        let mut state = self.lock();
        let removed = state
            .worlds
            .get_mut(world)
            .is_some_and(|players| players.remove(&player).is_some());
        if state.worlds.get(world).is_some_and(BTreeMap::is_empty) {
            state.worlds.remove(world);
            state.skipped_this_night.remove(world);
        }
        if removed {
            state.revision = state.revision.saturating_add(1);
        }
        removed
    }

    fn evaluate_locked(state: &SleepState, world: &str) -> SleepEvaluation {
        let allowed = state.config.world_allowed(world);
        let afk_excluded = state.config.effective_afk_excluded(world);
        let percentage = usize::from(state.config.effective_percentage(world));
        let players = state.worlds.get(world);
        let total_players = players.map_or(0, BTreeMap::len);
        let excluded_players = players.map_or(0, |map| {
            map.values().filter(|player| player.excluded).count()
        });
        let eligible: Vec<&SleepPlayer> = players
            .map(|map| {
                map.values()
                    .filter(|player| !player.excluded && !(afk_excluded && player.afk))
                    .collect()
            })
            .unwrap_or_default();
        let eligible_players = eligible.len();
        let sleeping_players = eligible.iter().filter(|player| player.sleeping).count();
        let required_players = if !allowed || eligible_players == 0 {
            0
        } else {
            (eligible_players * percentage).div_ceil(100).max(1)
        };
        SleepEvaluation {
            world: world.to_owned(),
            allowed,
            total_players,
            eligible_players,
            excluded_players,
            sleeping_players,
            required_players,
            skip_night: allowed && required_players > 0 && sleeping_players >= required_players,
        }
    }

    #[must_use]
    pub fn evaluate(&self, world: &str) -> SleepEvaluation {
        let state = self.lock();
        Self::evaluate_locked(&state, world)
    }

    /// Returns a broadcast once per night when the configured sleep threshold is met.
    pub fn try_skip(&self, world: &str) -> Option<SkipEvent> {
        self.try_skip_at(world, 0)
    }

    pub fn try_skip_at(&self, world: &str, now_ms: u64) -> Option<SkipEvent> {
        let mut state = self.lock();
        let evaluation = Self::evaluate_locked(&state, world);
        if !evaluation.skip_night || state.skipped_this_night.contains(world) {
            return None;
        }
        let message = format_broadcast(&state.config.broadcast_message, &evaluation);
        if !state.skipped_this_night.insert(world.to_owned()) {
            return None;
        }
        let smooth = state.config.smooth_night_skip;
        if smooth {
            state.transitions.insert(world.to_owned());
        }
        state.total_skips = state.total_skips.saturating_add(1);
        state.total_broadcasts = state.total_broadcasts.saturating_add(1);
        let reset_players: Vec<PlayerId> = state
            .worlds
            .get_mut(world)
            .map(|players| {
                let mut ids = Vec::new();
                for (player_id, player) in players.iter_mut() {
                    player.sleeping = false;
                    ids.push(*player_id);
                }
                ids
            })
            .unwrap_or_default();
        if now_ms > 0 {
            for player_id in reset_players {
                state.rest_resets.insert(player_id, now_ms);
            }
        }
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Some(SkipEvent {
            world: world.to_owned(),
            evaluation,
            message,
        })
    }

    pub fn last_rest_reset(&self, player: PlayerId) -> Option<u64> {
        self.lock().rest_resets.get(&player).copied()
    }

    pub fn queue_night_transition(&self, world: &str) {
        let mut state = self.lock();
        if state.transitions.insert(world.to_owned()) {
            state.revision = state.revision.saturating_add(1);
        }
    }

    pub fn cancel_night_transition(&self, world: &str) {
        let mut state = self.lock();
        if state.transitions.remove(world) {
            state.revision = state.revision.saturating_add(1);
        }
    }

    #[must_use]
    pub fn pending_transitions(&self) -> Vec<String> {
        self.lock().transitions.iter().cloned().collect()
    }

    /// Advances one smooth night step; returns the next world time and whether the skip finished.
    pub fn step_night_transition(&self, world: &str, current_time: i64) -> Option<(i64, bool)> {
        let mut state = self.lock();
        if !state.transitions.contains(world) {
            return None;
        }
        let step = state.config.night_step_ticks.max(1);
        let current = current_time.rem_euclid(24_000);
        let (next, done) = if current < 12000 || current.saturating_add(step) >= 25_000 {
            (1_000, true)
        } else {
            ((current.saturating_add(step)).rem_euclid(24_000), false)
        };
        if done {
            state.transitions.remove(world);
            state.revision = state.revision.saturating_add(1);
        }
        Some((next, done))
    }

    /// Resets the per-night guard and sleeping flags so the next night can skip again.
    pub fn start_night(&self, world: &str) {
        let mut state = self.lock();
        state.skipped_this_night.remove(world);
        state.transitions.remove(world);
        if let Some(players) = state.worlds.get_mut(world) {
            for player in players.values_mut() {
                player.sleeping = false;
            }
        }
        state.revision = state.revision.saturating_add(1);
    }

    #[must_use]
    pub fn panel_snapshot(&self) -> SleepPanelSnapshot {
        let state = self.lock();
        let sleeping_now: usize = state
            .worlds
            .values()
            .flat_map(BTreeMap::values)
            .filter(|player| player.sleeping)
            .count();
        SleepPanelSnapshot {
            plugin: PLUGIN_NAME.to_owned(),
            percentage: state.config.percentage,
            afk_excluded: state.config.afk_excluded,
            allowed_worlds: state.config.allowed_worlds.clone(),
            worlds_tracked: state.worlds.len(),
            sleeping_now,
            worlds_skipped: state.skipped_this_night.len(),
            total_skips: state.total_skips,
            total_broadcasts: state.total_broadcasts,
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
            format!("percentage: {}%", snapshot.percentage),
            format!("allowed_worlds: {}", snapshot.allowed_worlds.join(", ")),
            format!("afk_excluded: {}", snapshot.afk_excluded),
        ];
        PanelDescriptor::new(PLUGIN_NAME, Component::text("Sunrise Sleep"))
            .with_revision(snapshot.revision)
            .with_widgets(vec![
                PanelWidget::metric("percentage", f64::from(snapshot.percentage)),
                PanelWidget::metric("worlds_tracked", snapshot.worlds_tracked as f64),
                PanelWidget::metric("total_skips", snapshot.total_skips as f64),
                PanelWidget::metric("total_broadcasts", snapshot.total_broadcasts as f64),
                PanelWidget::log(lines),
            ])
    }
}

impl Default for SleepService {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SleepPanelSnapshot {
    pub plugin: String,
    pub percentage: u8,
    pub afk_excluded: bool,
    pub allowed_worlds: Vec<String>,
    pub worlds_tracked: usize,
    pub sleeping_now: usize,
    pub worlds_skipped: usize,
    pub total_skips: u64,
    pub total_broadcasts: u64,
    pub revision: u64,
}

pub fn plugin_meta() -> PluginMeta {
    PluginMeta::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION")).with_api_version(ApiVersion::new(8, 0))
}

pub struct SunriseSleepPlugin {
    meta: PluginMeta,
    service: Arc<SleepService>,
    task: Mutex<Option<FoliaTaskId>>,
}

impl SunriseSleepPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self::with_service(Arc::new(SleepService::new()))
    }

    #[must_use]
    pub fn with_service(service: Arc<SleepService>) -> Self {
        Self {
            meta: plugin_meta(),
            service,
            task: Mutex::new(None),
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<SleepService> {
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

impl Default for SunriseSleepPlugin {
    fn default() -> Self {
        Self::new()
    }
}

fn player_admin(server: &mut dyn ServerContext, player: PlayerId) -> bool {
    let mut allowed = false;
    server.with_player(player, &mut |target| {
        allowed = target.is_op() || target.has_permission(ADMIN_PERMISSION);
    });
    allowed
}

fn player_world(server: &mut dyn ServerContext, player: PlayerId) -> Option<String> {
    let mut world = None;
    server.with_player(player, &mut |target| {
        world = Some(target.location().world.as_str().to_owned());
    });
    world
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

fn player_excluded(server: &mut dyn ServerContext, player: PlayerId) -> bool {
    let mut excluded = false;
    server.with_player(player, &mut |target| {
        excluded = matches!(target.game_mode(), GameMode::Creative | GameMode::Spectator);
    });
    excluded
}

fn apply_weather_and_time(
    server: &mut dyn ServerContext,
    service: &SleepService,
    world_name: &str,
    world_id: &WorldId,
) {
    let config = service.config();
    let smooth = config.smooth_night_skip;
    let clear_weather = config.skip_weather;
    server.with_world(world_id, &mut |world| {
        let current = world.time().rem_euclid(24_000);
        if clear_weather {
            world.set_weather(WeatherState::Clear {
                duration_ticks: 12_000,
            });
        }
        if current >= 12_000 && !smooth {
            world.set_time(1_000);
        }
    });
    if smooth {
        service.queue_night_transition(world_name);
    }
}

fn send_progress(server: &mut dyn ServerContext, service: &SleepService, world: &str) {
    let config = service.config();
    if config.progress_display == "none" {
        return;
    }
    let evaluation = service.evaluate(world);
    let progress = if evaluation.required_players == 0 {
        0.0
    } else {
        (evaluation.sleeping_players as f32 / evaluation.required_players as f32).clamp(0.0, 1.0)
    };
    let text = Component::text(format!(
        "Sleep {}/{} ({}%)",
        evaluation.sleeping_players,
        evaluation.required_players,
        (progress * 100.0).round() as i32
    ));
    let online = server.online_player_ids();
    for player_id in online {
        let mut in_world = false;
        server.with_player(player_id, &mut |target| {
            in_world = target.location().world.as_str().eq_ignore_ascii_case(world);
        });
        if !in_world {
            continue;
        }
        if config.progress_display == "bossbar" {
            if let Ok(bar) = BossBar::new(
                text.clone(),
                BossBarColor::Blue,
                BossBarStyle::Progress,
                if progress == 0.0 { 0.001 } else { progress },
            ) {
                server.feedback_mut().show_boss_bar(player_id, &bar);
            }
        } else {
            server.feedback_mut().send_action_bar(player_id, &text);
        }
    }
}

fn record_rest_reset(server: &mut dyn ServerContext, player: PlayerId, now_ms: u64) {
    if let Ok(key) = NamespacedKey::new("sunrise_sleep", "last_rest_reset") {
        server.with_player(player, &mut |target| {
            target.pdc_mut().set(
                key.clone(),
                sunrise_plugin_sdk::pdc::PdcValue::Long(i64::try_from(now_ms).unwrap_or(i64::MAX)),
            );
        });
    }
}

fn handle_sleep_command(
    service: &SleepService,
    ctx: &CommandContext<'_>,
    server: &mut dyn ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(player) = ctx.actor.player_id() else {
        let message = format!("{SLEEP_PREFIX} Player-only command.");
        sink.send_message(&message);
        return CommandResult::Error(message);
    };
    let subcommand = ctx.args.first().map(String::as_str);
    let world = ctx
        .args
        .get(1)
        .cloned()
        .or_else(|| player_world(server, player))
        .unwrap_or_else(|| "world".to_owned());
    match subcommand {
        None | Some("sleep") => {
            let excluded = player_excluded(server, player);
            if let Err(err) = service.update_player_state(&world, player, true, false, excluded) {
                let message = format!("{SLEEP_PREFIX} {err}");
                sink.send_message(&message);
                return CommandResult::Error(message);
            }
            send_progress(server, service, &world);
            if let Some(event) = service.try_skip_at(&world, now_ms()) {
                if let Ok(world_id) = WorldId::new(world.clone()) {
                    apply_weather_and_time(server, service, &world, &world_id);
                }
                record_rest_reset(server, player, now_ms());
                server.broadcast(&Component::text(event.message.clone()));
                let message = format!(
                    "{SLEEP_PREFIX} Night skipped in {} ({}/{} sleeping).",
                    event.evaluation.world,
                    event.evaluation.sleeping_players,
                    event.evaluation.eligible_players
                );
                sink.send_message(&message);
                return CommandResult::Ok(Some(message));
            }
            let evaluation = service.evaluate(&world);
            let message = format!(
                "{SLEEP_PREFIX} Sleeping in {}: {}/{} required players.",
                evaluation.world, evaluation.sleeping_players, evaluation.required_players
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some("wake") => {
            let excluded = player_excluded(server, player);
            if let Err(err) = service.update_player_state(&world, player, false, false, excluded) {
                let message = format!("{SLEEP_PREFIX} {err}");
                sink.send_message(&message);
                return CommandResult::Error(message);
            }
            send_progress(server, service, &world);
            let message = format!("{SLEEP_PREFIX} You are no longer sleeping.");
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some("afk") => {
            let excluded = player_excluded(server, player);
            if let Err(err) = service.update_player_state(&world, player, false, true, excluded) {
                let message = format!("{SLEEP_PREFIX} {err}");
                sink.send_message(&message);
                return CommandResult::Error(message);
            }
            let message = format!("{SLEEP_PREFIX} Marked AFK; excluded from sleep counts.");
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some("status") => {
            let evaluation = service.evaluate(&world);
            let message = format!(
                "{SLEEP_PREFIX} {} ({}/{} eligible sleeping, {} required, allowed: {}).",
                evaluation.world,
                evaluation.sleeping_players,
                evaluation.eligible_players,
                evaluation.required_players,
                evaluation.allowed
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some("percent") => {
            if !player_admin(server, player) {
                let message =
                    format!("{SLEEP_PREFIX} You do not have permission to change sleep percent.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            }
            let Some(value) = ctx.args.get(1).and_then(|raw| raw.parse::<u8>().ok()) else {
                return CommandResult::Usage("/sleep percent <1-100>".to_owned());
            };
            let mut config = service.config();
            config.percentage = value;
            if let Err(err) = service.configure(config) {
                let message = format!("{SLEEP_PREFIX} {err}");
                sink.send_message(&message);
                return CommandResult::Error(message);
            }
            let store = ScopedConfigStore::new(server.config(), PLUGIN_NAME);
            if let Err(err) = service.persist_config(&store) {
                let message = format!("{SLEEP_PREFIX} Failed to save config: {err}");
                sink.send_message(&message);
                return CommandResult::Error(message);
            }
            let message = format!("{SLEEP_PREFIX} Sleep percentage set to {value}%.");
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some("reload") => {
            if !player_admin(server, player) {
                let message =
                    format!("{SLEEP_PREFIX} You do not have permission to reload config.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            }
            let store = ScopedConfigStore::new(server.config(), PLUGIN_NAME);
            match service.reload_config(&store) {
                Ok(config) => {
                    let message = format!(
                        "{SLEEP_PREFIX} Config reloaded: percentage={}% afk_excluded={}",
                        config.percentage, config.afk_excluded
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{SLEEP_PREFIX} Reload failed: {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        Some(other) => {
            let message = format!("{SLEEP_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&message);
            CommandResult::Usage(message)
        }
    }
}

fn register_events(ctx: &mut PluginContext<'_>, service: Arc<SleepService>) {
    let interact_service = Arc::clone(&service);
    ctx.subscribe::<PlayerInteractEvent>(EventPriority::Normal, move |event, server| {
        if event.action != InteractAction::RightClickBlock {
            return;
        }
        let Some(pos) = event.clicked_block else {
            return;
        };
        let world_id = event.world.clone();
        let mut is_bed = false;
        server.with_world(&world_id, &mut |world| {
            is_bed = world.get_block(pos).material.key().key().ends_with("_bed");
        });
        if !is_bed {
            return;
        }
        let world_name = world_id.as_str().to_owned();
        let excluded = player_excluded(server, event.player);
        let _ =
            interact_service.update_player_state(&world_name, event.player, true, false, excluded);
        send_progress(server, &interact_service, &world_name);
        if let Some(skip) = interact_service.try_skip_at(&world_name, now_ms()) {
            apply_weather_and_time(server, &interact_service, &world_name, &world_id);
            record_rest_reset(server, event.player, now_ms());
            server.broadcast(&Component::text(skip.message));
        }
    });
    let move_service = Arc::clone(&service);
    ctx.subscribe::<PlayerMoveEvent>(EventPriority::Normal, move |event, _server| {
        if event.from.block_pos() != event.to.block_pos() {
            move_service.wake_player(event.player);
        }
    });
    let quit_service = Arc::clone(&service);
    ctx.subscribe::<PlayerQuitEvent>(EventPriority::Normal, move |event, _server| {
        quit_service.remove_player_everywhere(event.player);
    });
    let join_service = Arc::clone(&service);
    ctx.subscribe::<PlayerJoinEvent>(EventPriority::Normal, move |event, server| {
        let mut world = None;
        let mut excluded = false;
        server.with_player(event.player, &mut |target| {
            world = Some(target.location().world.as_str().to_owned());
            excluded = matches!(target.game_mode(), GameMode::Creative | GameMode::Spectator);
        });
        if let Some(world) = world {
            let _ = join_service.update_player_state(&world, event.player, false, false, excluded);
        }
    });
    let mode_service = Arc::clone(&service);
    ctx.subscribe::<PlayerGameModeChangeEvent>(EventPriority::Normal, move |event, server| {
        let mut world = None;
        server.with_player(event.player, &mut |target| {
            world = Some(target.location().world.as_str().to_owned());
        });
        if let Some(world) = world {
            let excluded = matches!(
                event.new_game_mode,
                GameMode::Creative | GameMode::Spectator
            );
            let _ = mode_service.update_player_state(&world, event.player, false, false, excluded);
        }
    });
    let phantom_service = Arc::clone(&service);
    ctx.subscribe::<CreatureSpawnEvent>(EventPriority::Normal, move |event, _server| {
        if !phantom_service.config().prevent_phantoms {
            return;
        }
        if event.entity_type.key() == "phantom" {
            let world = event.location.world.as_str();
            if !world.is_empty() && phantom_service.config().world_allowed(world) {
                event.cancelled = true;
            }
        }
    });
}

impl Plugin for SunriseSleepPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let config_result = {
            let store = ctx.config();
            if !store.exists(CONFIG_PATH) {
                let config = SleepConfig::default();
                save_config(&store, &config)?;
                Ok(config)
            } else {
                load_config(&store)
            }
        };
        let config = match config_result {
            Ok(config) => config,
            Err(err) => {
                ctx.logger().warn(
                    PLUGIN_NAME,
                    &format!("failed to load config, using defaults: {err}"),
                );
                SleepConfig::default()
            }
        };
        if let Err(err) = self.service.configure(config) {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("invalid sleep config: {err}"));
        }
        self.service.set_data_dir(ctx.data_dir());
        if let Err(err) = self.service.load_state() {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to load state: {err}"));
        }
        let command_service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("sleep")
                .description("Sleep to skip the night and check sleep status")
                .usage("/sleep <sleep|wake|afk|status|percent|reload> [value]")
                .subcommand(CommandSpec::new("sleep").arg(ArgSpec::optional("world")))
                .subcommand(CommandSpec::new("wake").arg(ArgSpec::optional("world")))
                .subcommand(CommandSpec::new("afk").arg(ArgSpec::optional("world")))
                .subcommand(CommandSpec::new("status").arg(ArgSpec::optional("world")))
                .subcommand(CommandSpec::new("percent").arg(ArgSpec::required("percentage")))
                .subcommand(CommandSpec::new("reload")),
            Box::new(move |command_ctx, server, sink| {
                handle_sleep_command(&command_service, command_ctx, server, sink)
            }),
        )?;
        register_events(ctx, Arc::clone(&self.service));
        let folia_owner = ctx.folia_owner();
        let tick_service = Arc::clone(&self.service);
        let task_id = ctx.server().global_scheduler_mut().run_at_fixed_rate(
            &folia_owner,
            1,
            1,
            Box::new(move |server, _handle| {
                for world in tick_service.pending_transitions() {
                    let Ok(world_id) = WorldId::new(world.clone()) else {
                        tick_service.cancel_night_transition(&world);
                        continue;
                    };
                    server.with_world(&world_id, &mut |world_view| {
                        if let Some((next, _done)) =
                            tick_service.step_night_transition(&world, world_view.time())
                        {
                            world_view.set_time(next);
                        }
                    });
                }
            }),
        )?;
        *self.task.lock().unwrap_or_else(PoisonError::into_inner) = Some(task_id);
        ctx.register_service(Arc::clone(&self.service))?;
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
            let owner = ctx.folia_owner();
            let _ = ctx.server().global_scheduler_mut().cancel(&owner, id);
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
    fn config_validation_and_world_filtering() {
        let service = SleepService::new();
        let config = SleepConfig {
            percentage: 0,
            ..SleepConfig::default()
        };
        assert_eq!(
            service.configure(config),
            Err(SleepError::InvalidPercentage)
        );
        let config = SleepConfig {
            allowed_worlds: vec![],
            ..SleepConfig::default()
        };
        assert_eq!(service.configure(config), Err(SleepError::InvalidWorlds));
        let config = SleepConfig {
            broadcast_message: "  ".to_owned(),
            ..SleepConfig::default()
        };
        assert_eq!(service.configure(config), Err(SleepError::InvalidMessage));

        let config = SleepConfig {
            percentage: 50,
            allowed_worlds: vec!["world".to_owned()],
            afk_excluded: true,
            broadcast_message: "night skipped in {world}".to_owned(),
            ..SleepConfig::default()
        };
        ok(service.configure(config));
        ok(service.update_player("world", player(1), true, false));
        ok(service.update_player("world_nether", player(1), true, false));
        let world_eval = service.evaluate("world");
        assert!(world_eval.allowed);
        assert!(world_eval.skip_night);
        let nether_eval = service.evaluate("world_nether");
        assert!(!nether_eval.allowed);
        assert!(!nether_eval.skip_night);
        assert_eq!(service.try_skip("world_nether"), None);
    }

    #[test]
    fn percentage_threshold_and_afk_exclusion() {
        let config = SleepConfig {
            percentage: 60,
            allowed_worlds: vec!["world".to_owned()],
            afk_excluded: true,
            broadcast_message: "{sleeping}/{eligible} in {world} (need {required})".to_owned(),
            ..SleepConfig::default()
        };
        let service = SleepService::with_config(config);
        for id in 1..=5 {
            ok(service.update_player("world", player(id), false, false));
        }
        assert_eq!(service.evaluate("world").required_players, 3);
        ok(service.update_player("world", player(1), true, false));
        ok(service.update_player("world", player(2), true, false));
        assert!(!service.evaluate("world").skip_night);
        ok(service.update_player("world", player(3), false, true));
        let evaluation = service.evaluate("world");
        assert_eq!(evaluation.total_players, 5);
        assert_eq!(evaluation.eligible_players, 4);
        assert_eq!(evaluation.required_players, 3);
        ok(service.update_player("world", player(4), true, false));
        let evaluation = service.evaluate("world");
        assert_eq!(evaluation.sleeping_players, 3);
        assert!(evaluation.skip_night);

        let event = match service.try_skip("world") {
            Some(event) => event,
            None => panic!("expected skip event"),
        };
        assert_eq!(event.message, "3/4 in world (need 3)");
        assert_eq!(service.evaluate("world").sleeping_players, 0);
        assert_eq!(service.try_skip("world"), None);
        assert_eq!(service.panel_snapshot().total_skips, 1);
        assert_eq!(service.panel_snapshot().total_broadcasts, 1);

        service.start_night("world");
        ok(service.update_player("world", player(1), true, false));
        ok(service.update_player("world", player(2), true, false));
        ok(service.update_player("world", player(4), true, false));
        assert!(service.try_skip("world").is_some());
        assert_eq!(service.panel_snapshot().total_skips, 2);

        let config = SleepConfig {
            afk_excluded: false,
            ..service.config()
        };
        ok(service.configure(config));
        for id in 1..=5 {
            ok(service.update_player("world", player(id), id <= 3, id == 5));
        }
        let evaluation = service.evaluate("world");
        assert_eq!(evaluation.eligible_players, 5);
        assert_eq!(evaluation.sleeping_players, 3);
        assert_eq!(evaluation.required_players, 3);
        assert!(evaluation.skip_night);
    }

    #[test]
    fn no_skip_when_all_eligible_afk_and_remove_player() {
        let service = SleepService::new();
        ok(service.update_player("world", player(1), false, true));
        let evaluation = service.evaluate("world");
        assert_eq!(evaluation.eligible_players, 0);
        assert_eq!(evaluation.required_players, 0);
        assert!(!evaluation.skip_night);
        assert_eq!(service.try_skip("world"), None);
        assert!(service.remove_player("world", player(1)));
        assert!(!service.remove_player("world", player(1)));
        assert_eq!(service.panel_snapshot().worlds_tracked, 0);
    }

    #[test]
    fn config_toml_round_trip_and_crash_restart() {
        use sunrise_plugin_sdk::config::MemoryConfigStore;
        let store = MemoryConfigStore::new();
        let config = SleepConfig {
            percentage: 75,
            allowed_worlds: vec!["world".to_owned()],
            afk_excluded: false,
            broadcast_message: "skip {world}".to_owned(),
            ..SleepConfig::default()
        };
        ok(save_config(&store, &config));
        assert_eq!(ok(load_config(&store)), config);

        let dir =
            std::env::temp_dir().join(format!("sunrise-sleep-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ok(std::fs::create_dir_all(&dir));
        let service = SleepService::with_config(config.clone());
        service.set_data_dir(dir.clone());
        ok(service.update_player("world", player(1), true, false));
        assert!(service.try_skip("world").is_some());
        ok(service.persist_state());

        let restarted = SleepService::new();
        restarted.set_data_dir(dir.clone());
        assert!(ok(restarted.load_state()));
        assert_eq!(restarted.panel_snapshot().total_skips, 1);
        assert_eq!(restarted.panel_snapshot().total_broadcasts, 1);
        ok(restarted.reload_config(&store));
        assert_eq!(restarted.config().percentage, 75);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wake_quit_and_bed_hooks() {
        use sunrise_plugin_sdk::event::dispatch_event_observe;
        use sunrise_plugin_sdk::events::player::{PlayerMoveEvent, PlayerQuitEvent};
        use sunrise_plugin_sdk::identity::WorldId;
        use sunrise_plugin_sdk::spatial::Location;
        let dir = std::env::temp_dir().join(format!("sunrise-sleep-hook-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ok(std::fs::create_dir_all(&dir));
        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        let mut manager = PluginManager::new();
        let plugin = SunriseSleepPlugin::new();
        let service = plugin.service();
        assert!(manager.register(Box::new(plugin)).is_ok());
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let world = ok(WorldId::new("world"));
        ok(service.update_player("world", player(1), true, false));
        ok(service.update_player("world", player(2), false, false));
        let mut quit = PlayerQuitEvent {
            player: player(2),
            quit_message: None,
        };
        ok(dispatch_event_observe(&mut host, &mut quit));
        assert_eq!(service.evaluate("world").total_players, 1);
        let mut mv = PlayerMoveEvent {
            player: player(1),
            from: Location::at(world.clone(), 0.0, 64.0, 0.0),
            to: Location::at(world, 1.0, 64.0, 0.0),
            cancelled: false,
        };
        ok(dispatch_event_observe(&mut host, &mut mv));
        assert_eq!(service.evaluate("world").sleeping_players, 0);
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_and_lifecycle() {
        let dir =
            std::env::temp_dir().join(format!("sunrise-sleep-lifecycle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let service = SleepService::new();
        service.start_night("world");
        ok(service.update_player("world", player(1), true, false));
        assert!(service.try_skip("world").is_some());
        let snapshot = service.panel_snapshot();
        assert_eq!(snapshot.plugin, PLUGIN_NAME);
        assert_eq!(snapshot.total_skips, 1);
        assert_eq!(snapshot.total_broadcasts, 1);
        let value: serde_json::Value = ok(serde_json::from_str(&service.panel_snapshot_json()));
        assert_eq!(value["plugin"], PLUGIN_NAME);
        assert_eq!(value["total_skips"], 1);
        let _ = format!("{:?}", service.panel_descriptor());

        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        let mut manager = PluginManager::new();
        assert!(
            manager
                .register(Box::new(SunriseSleepPlugin::new()))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn per_world_override_exclusion_and_smooth_steps() {
        let service = SleepService::new();
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "world".to_owned(),
            WorldSleepOverride {
                percentage: Some(100),
                afk_excluded: Some(true),
                enabled: Some(true),
            },
        );
        let config = SleepConfig {
            percentage: 50,
            allowed_worlds: vec!["world".to_owned()],
            per_world: overrides,
            smooth_night_skip: true,
            night_step_ticks: 100,
            ..SleepConfig::default()
        };
        ok(service.configure(config));
        ok(service.update_player_state("world", player(1), true, false, false));
        ok(service.update_player_state("world", player(2), false, false, true));
        let evaluation = service.evaluate("world");
        assert_eq!(evaluation.eligible_players, 1);
        assert_eq!(evaluation.excluded_players, 1);
        assert_eq!(evaluation.required_players, 1);
        assert!(evaluation.skip_night);
        let event = service.try_skip_at("world", 1_000);
        assert!(event.is_some());
        assert!(service.pending_transitions().contains(&"world".to_owned()));
        assert_eq!(
            service.step_night_transition("world", 13_000),
            Some((13_100, false))
        );
        assert_eq!(
            service.step_night_transition("world", 24_950),
            Some((1_000, true))
        );
        assert!(service.pending_transitions().is_empty());
        let mut invalid_display = SleepConfig {
            progress_display: "toast".to_owned(),
            ..SleepConfig::default()
        };
        assert_eq!(
            service.configure(invalid_display.clone()),
            Err(SleepError::InvalidDisplay)
        );
        invalid_display.progress_display = "actionbar".to_owned();
        invalid_display.night_step_ticks = 0;
        assert_eq!(
            service.configure(invalid_display),
            Err(SleepError::InvalidNightStep)
        );
    }

    #[test]
    fn instant_weather_skip_progress_feedback_and_phantom_guard() {
        use sunrise_plugin_sdk::component::Component;
        use sunrise_plugin_sdk::entity::SpawnReason;
        use sunrise_plugin_sdk::events::entity::CreatureSpawnEvent;
        use sunrise_plugin_sdk::feedback::FeedbackEvent;
        use sunrise_plugin_sdk::identity::WorldId;
        use sunrise_plugin_sdk::item::MaterialId;
        use sunrise_plugin_sdk::pdc::NamespacedKey;
        use sunrise_plugin_sdk::player::{MockPlayer, Player as _};
        use sunrise_plugin_sdk::server::Server as _;
        use sunrise_plugin_sdk::spatial::Location;
        use sunrise_plugin_sdk::world::BlockState;

        let dir =
            std::env::temp_dir().join(format!("sunrise-sleep-progress-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ok(std::fs::create_dir_all(&dir));
        let world = ok(WorldId::new("world"));
        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        ok(host.server_mut().create_world(&world));
        let player_id = PlayerId::new(71);
        let mut mock = MockPlayer::new(
            player_id,
            "Sleeper",
            Location::at(world.clone(), 0.0, 64.0, 0.0),
        );
        mock.set_game_mode(GameMode::Survival);
        host.server_mut().add_player(mock);
        let mut manager = PluginManager::new();
        let plugin = SunriseSleepPlugin::new();
        let service = plugin.service();
        assert!(manager.register(Box::new(plugin)).is_ok());
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        ok(service.configure(SleepConfig {
            percentage: 100,
            allowed_worlds: vec!["world".to_owned()],
            smooth_night_skip: false,
            progress_display: "actionbar".to_owned(),
            ..SleepConfig::default()
        }));
        ok(service.update_player_state("world", player_id, true, false, false));
        let evaluation = service.evaluate("world");
        assert!(evaluation.skip_night);
        send_progress(&mut host, &service, "world");
        assert!(host.feedback().events().iter().any(|event| matches!(
            event,
            FeedbackEvent::ActionBar { player, .. } if *player == player_id
        )));
        let event = service.try_skip_at("world", 5_000);
        assert!(event.is_some());
        assert_eq!(service.last_rest_reset(player_id), Some(5_000));
        host.server_mut().with_world(&world, &mut |world_view| {
            world_view.set_time(13_000);
        });
        apply_weather_and_time(&mut host, &service, "world", &world);
        let mut time = 0i64;
        let mut weather = WeatherState::Clear { duration_ticks: 0 };
        host.server_mut().with_world(&world, &mut |world_view| {
            time = world_view.time();
            weather = world_view.weather();
        });
        assert_eq!(time, 1_000);
        assert!(matches!(weather, WeatherState::Clear { .. }));

        let mut spawn = CreatureSpawnEvent {
            entity_id: sunrise_plugin_sdk::entity::EntityId(1),
            entity_type: ok(NamespacedKey::minecraft("phantom")),
            location: Location::at(world.clone(), 0.0, 100.0, 0.0),
            spawn_reason: SpawnReason::Natural,
            cancelled: false,
        };
        ok(sunrise_plugin_sdk::event::dispatch_event(
            &mut host, &mut spawn,
        ));
        assert!(spawn.cancelled);
        let _ = host.server_mut().with_world(&world, &mut |view| {
            let _ = view.set_block(
                sunrise_plugin_sdk::spatial::BlockPos::new(0, 64, 0),
                BlockState::new(ok(MaterialId::minecraft("red_bed"))),
            );
        });
        let _ = Component::text("progress");
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
