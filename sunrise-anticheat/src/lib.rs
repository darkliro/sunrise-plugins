#![forbid(unsafe_code)]
//! `sunrise-anticheat`: deterministic movement/combat checks, violation decay and progressive actions.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::admin::BanEntry;
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::config::{ConfigStore, ScopedConfigStore};
use sunrise_plugin_sdk::error::{SdkError, SdkResult};
use sunrise_plugin_sdk::event::EventPriority;
use sunrise_plugin_sdk::events::entity::EntityDamageByEntityEvent;
use sunrise_plugin_sdk::events::player::{PlayerMoveEvent, PlayerQuitEvent};
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext, ServerContext};
use sunrise_plugin_sdk::spatial::{BlockPos, Location};
use sunrise_plugin_sdk::world_services::GameMode;

mod storage;
use crate::storage::{atomic_write, confined_read_path, confined_write_path};

pub const PLUGIN_NAME: &str = "sunrise-anticheat";
pub const AC_PREFIX: &str = "[Anticheat]";
pub const ADMIN_PERMISSION: &str = "sunrise.anticheat.admin";
pub const STAFF_PERMISSION: &str = "sunrise.anticheat.staff";
pub const CONFIG_PATH: &str = "anticheat.toml";
pub const STATE_FILE: &str = "anticheat-state.json";
const STATE_VERSION: u32 = 1;
pub const MAX_AUDIT_ENTRIES: usize = 128;
pub const MAX_MONITORED_PLAYERS: usize = 4_096;
pub const MAX_PENDING_ALERTS: usize = 256;
pub const DEFAULT_MAX_SPEED_BPS: f64 = 7.5;
pub const DEFAULT_MAX_AIRBORNE_TICKS: u32 = 40;
pub const DEFAULT_MIN_FALL_DISTANCE: f64 = 3.0;
pub const DEFAULT_MAX_TIMER_RATIO: f64 = 1.25;
pub const DEFAULT_MAX_PACKETS_PER_SEC: f64 = 80.0;
pub const DEFAULT_MAX_REACH: f64 = 3.5;
pub const DEFAULT_MAX_KILLAURA_ANGLE_DEG: f64 = 75.0;
pub const DEFAULT_MAX_CPS: f64 = 12.0;
pub const DEFAULT_WARN_AT: u32 = 5;
pub const DEFAULT_KICK_AT: u32 = 10;
pub const DEFAULT_BAN_AT: u32 = 20;
pub const DEFAULT_DECAY_INTERVAL_MS: u64 = 10_000;
pub const DEFAULT_DECAY_AMOUNT: u32 = 1;

fn current_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

pub fn load_config(store: &dyn ConfigStore) -> SdkResult<AnticheatConfig> {
    match store.load_raw(CONFIG_PATH)? {
        Some(raw) => {
            let config: AnticheatConfig = toml::from_str(&raw)
                .map_err(|err| SdkError::ConfigError(format!("invalid {CONFIG_PATH}: {err}")))?;
            if !config.validate() {
                return Err(SdkError::ConfigError(format!(
                    "invalid {CONFIG_PATH}: thresholds must be positive, finite and ordered"
                )));
            }
            Ok(config)
        }
        None => Ok(AnticheatConfig::default()),
    }
}

pub fn save_config(store: &dyn ConfigStore, config: &AnticheatConfig) -> SdkResult<()> {
    if !config.validate() {
        return Err(SdkError::ConfigError(
            "refusing to save invalid anticheat config".to_owned(),
        ));
    }
    let raw = toml::to_string(config)
        .map_err(|err| SdkError::ConfigError(format!("failed to render {CONFIG_PATH}: {err}")))?;
    store.save_raw(CONFIG_PATH, &raw)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnticheatError {
    InvalidObservation,
    InvalidConfig,
    InvalidName,
    PlayerLimitReached,
    InvalidToggle,
}

impl fmt::Display for AnticheatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidObservation => {
                f.write_str("observation values must be finite and non-negative")
            }
            Self::InvalidConfig => f.write_str("thresholds must be positive, finite and ordered"),
            Self::InvalidName => f.write_str("player name must be 1-32 printable characters"),
            Self::PlayerLimitReached => f.write_str("monitored player limit reached"),
            Self::InvalidToggle => f.write_str("alert toggle must be on or off"),
        }
    }
}

impl std::error::Error for AnticheatError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckKind {
    Speed,
    Fly,
    NoFall,
    Timer,
    PacketFlood,
    Reach,
    Killaura,
    AutoClicker,
}

impl CheckKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Speed => "speed",
            Self::Fly => "fly",
            Self::NoFall => "nofall",
            Self::Timer => "timer",
            Self::PacketFlood => "packet_flood",
            Self::Reach => "reach",
            Self::Killaura => "killaura",
            Self::AutoClicker => "autoclicker",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "speed" => Some(Self::Speed),
            "fly" => Some(Self::Fly),
            "nofall" | "no_fall" => Some(Self::NoFall),
            "timer" => Some(Self::Timer),
            "packet_flood" | "packetflood" | "flood" => Some(Self::PacketFlood),
            "reach" => Some(Self::Reach),
            "killaura" | "kill_aura" | "angle" => Some(Self::Killaura),
            "autoclicker" | "auto_clicker" | "cps" => Some(Self::AutoClicker),
            _ => None,
        }
    }

    #[must_use]
    pub const fn is_movement(self) -> bool {
        matches!(
            self,
            Self::Speed | Self::Fly | Self::NoFall | Self::Timer | Self::PacketFlood
        )
    }

    #[must_use]
    pub const fn weight(self) -> u32 {
        match self {
            Self::Speed | Self::Timer | Self::PacketFlood => 1,
            Self::Fly | Self::NoFall | Self::Reach | Self::AutoClicker => 2,
            Self::Killaura => 3,
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::Speed => 0,
            Self::Fly => 1,
            Self::NoFall => 2,
            Self::Timer => 3,
            Self::PacketFlood => 4,
            Self::Reach => 5,
            Self::Killaura => 6,
            Self::AutoClicker => 7,
        }
    }

    const ALL: [Self; 8] = [
        Self::Speed,
        Self::Fly,
        Self::NoFall,
        Self::Timer,
        Self::PacketFlood,
        Self::Reach,
        Self::Killaura,
        Self::AutoClicker,
    ];
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AnticheatConfig {
    pub max_speed_bps: f64,
    pub max_airborne_ticks: u32,
    pub min_fall_distance: f64,
    pub max_timer_ratio: f64,
    pub max_packets_per_sec: f64,
    pub max_reach: f64,
    pub max_killaura_angle_deg: f64,
    pub max_cps: f64,
    pub warn_at: u32,
    pub kick_at: u32,
    pub ban_at: u32,
    pub decay_interval_ms: u64,
    pub decay_amount: u32,
}

impl Default for AnticheatConfig {
    fn default() -> Self {
        Self {
            max_speed_bps: DEFAULT_MAX_SPEED_BPS,
            max_airborne_ticks: DEFAULT_MAX_AIRBORNE_TICKS,
            min_fall_distance: DEFAULT_MIN_FALL_DISTANCE,
            max_timer_ratio: DEFAULT_MAX_TIMER_RATIO,
            max_packets_per_sec: DEFAULT_MAX_PACKETS_PER_SEC,
            max_reach: DEFAULT_MAX_REACH,
            max_killaura_angle_deg: DEFAULT_MAX_KILLAURA_ANGLE_DEG,
            max_cps: DEFAULT_MAX_CPS,
            warn_at: DEFAULT_WARN_AT,
            kick_at: DEFAULT_KICK_AT,
            ban_at: DEFAULT_BAN_AT,
            decay_interval_ms: DEFAULT_DECAY_INTERVAL_MS,
            decay_amount: DEFAULT_DECAY_AMOUNT,
        }
    }
}

impl AnticheatConfig {
    #[must_use]
    pub fn validate(&self) -> bool {
        [
            self.max_speed_bps,
            self.max_timer_ratio,
            self.max_packets_per_sec,
            self.max_reach,
            self.max_killaura_angle_deg,
            self.max_cps,
        ]
        .into_iter()
        .all(|value| value.is_finite() && value > 0.0)
            && self.min_fall_distance.is_finite()
            && self.min_fall_distance >= 0.0
            && self.max_airborne_ticks > 0
            && self.decay_interval_ms > 0
            && self.decay_amount > 0
            && self.warn_at > 0
            && self.warn_at < self.kick_at
            && self.kick_at < self.ban_at
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct MovementObservation {
    pub horizontal_distance: f64,
    pub delta_ms: u64,
    pub airborne_ticks: u32,
    pub fall_distance: f64,
    pub client_on_ground: bool,
    pub packets: u32,
    pub window_ms: u64,
    pub timer_packets: u32,
    pub timer_window_ms: u64,
    pub exempt: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CombatObservation {
    pub distance: f64,
    pub angle_deg: f64,
    pub clicks: u32,
    pub window_ms: u64,
    pub exempt: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressiveAction {
    Warn,
    Kick,
    Ban,
}

impl ProgressiveAction {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Warn => "warn",
            Self::Kick => "kick",
            Self::Ban => "ban",
        }
    }

    const fn rank(self) -> u8 {
        match self {
            Self::Warn => 1,
            Self::Kick => 2,
            Self::Ban => 3,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AlertRecord {
    pub player: u128,
    pub name: String,
    pub checks: Vec<CheckKind>,
    pub vl: u32,
    pub action: Option<ProgressiveAction>,
    pub timestamp_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ViolationOutcome {
    pub player: u128,
    pub vl: u32,
    pub added_vl: u32,
    pub decayed_vl: u32,
    pub violations: usize,
    pub checks: Vec<CheckKind>,
    pub action: Option<ProgressiveAction>,
    pub alerted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PlayerViolationView {
    pub player: u128,
    pub name: String,
    pub vl: u32,
    pub highest_action: Option<ProgressiveAction>,
    pub total_events: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub timestamp_ms: u64,
    pub player: u128,
    pub name: String,
    pub action: ProgressiveAction,
    pub vl: u32,
    pub checks: Vec<CheckKind>,
    pub manual: bool,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredPlayer {
    player: PlayerId,
    name: String,
    vl: u32,
    last_violation_ms: u64,
    last_decay_ms: u64,
    highest_action: u8,
    total_events: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    players: Vec<StoredPlayer>,
    #[serde(default)]
    check_counts: [u64; 8],
    #[serde(default)]
    alerts_enabled: bool,
    #[serde(default)]
    total_decays: u64,
    #[serde(default)]
    warnings_issued: u64,
    #[serde(default)]
    kicks_issued: u64,
    #[serde(default)]
    bans_issued: u64,
    #[serde(default)]
    audit_log: Vec<AuditEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AnticheatPanelSnapshot {
    pub plugin: String,
    pub monitored_players: usize,
    pub total_violations: u64,
    pub movement_violations: u64,
    pub combat_violations: u64,
    pub total_decays: u64,
    pub warnings_issued: u64,
    pub kicks_issued: u64,
    pub bans_issued: u64,
    pub alerts_enabled: bool,
    pub pending_alerts: usize,
    pub audit_entries: usize,
    pub revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PlayerState {
    name: String,
    vl: u32,
    last_violation_ms: u64,
    last_decay_ms: u64,
    highest_action: u8,
    total_events: u64,
}

#[derive(Clone, Debug, Default)]
struct Activity {
    window_start_ms: u64,
    move_packets: u32,
    attack_clicks: u32,
    last_move_ms: Option<u64>,
}

struct AnticheatState {
    config: AnticheatConfig,
    players: BTreeMap<PlayerId, PlayerState>,
    check_counts: [u64; 8],
    pending_alerts: Vec<AlertRecord>,
    audit_log: Vec<AuditEntry>,
    activity: BTreeMap<PlayerId, Activity>,
    alerts_enabled: bool,
    total_decays: u64,
    warnings_issued: u64,
    kicks_issued: u64,
    bans_issued: u64,
    revision: u64,
}

impl Default for AnticheatState {
    fn default() -> Self {
        Self {
            config: AnticheatConfig::default(),
            players: BTreeMap::new(),
            check_counts: [0; 8],
            pending_alerts: Vec::new(),
            audit_log: Vec::new(),
            activity: BTreeMap::new(),
            alerts_enabled: true,
            total_decays: 0,
            warnings_issued: 0,
            kicks_issued: 0,
            bans_issued: 0,
            revision: 0,
        }
    }
}

pub struct AnticheatService {
    state: Mutex<AnticheatState>,
    data_dir: Mutex<Option<PathBuf>>,
    write_lock: Arc<Mutex<()>>,
    last_written_revision: Arc<Mutex<u64>>,
}

impl Default for AnticheatService {
    fn default() -> Self {
        Self::new()
    }
}

fn valid_name(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty() && trimmed.chars().count() <= 32 && !trimmed.chars().any(char::is_control)
}

fn non_negative_finite(value: f64) -> bool {
    value.is_finite() && value >= 0.0
}

impl AnticheatService {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(AnticheatState::default()),
            data_dir: Mutex::new(None),
            write_lock: Arc::new(Mutex::new(())),
            last_written_revision: Arc::new(Mutex::new(0)),
        }
    }

    pub fn with_config(config: AnticheatConfig) -> Result<Self, AnticheatError> {
        if !config.validate() {
            return Err(AnticheatError::InvalidConfig);
        }
        Ok(Self {
            state: Mutex::new(AnticheatState {
                config,
                ..AnticheatState::default()
            }),
            data_dir: Mutex::new(None),
            write_lock: Arc::new(Mutex::new(())),
            last_written_revision: Arc::new(Mutex::new(0)),
        })
    }

    fn lock(&self) -> MutexGuard<'_, AnticheatState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set_data_dir(&self, dir: PathBuf) {
        *self.data_dir.lock().unwrap_or_else(PoisonError::into_inner) = Some(dir);
    }

    pub fn reload_config(&self, store: &dyn ConfigStore) -> SdkResult<AnticheatConfig> {
        let config = load_config(store)?;
        self.set_config(config.clone())
            .map_err(|err| SdkError::ConfigError(err.to_string()))?;
        Ok(config)
    }

    pub fn persist_config(&self, store: &dyn ConfigStore) -> SdkResult<()> {
        save_config(store, &self.config())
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
            players: state
                .players
                .iter()
                .map(|(player, entry)| StoredPlayer {
                    player: *player,
                    name: entry.name.clone(),
                    vl: entry.vl,
                    last_violation_ms: entry.last_violation_ms,
                    last_decay_ms: entry.last_decay_ms,
                    highest_action: entry.highest_action,
                    total_events: entry.total_events,
                })
                .collect(),
            check_counts: state.check_counts,
            alerts_enabled: state.alerts_enabled,
            total_decays: state.total_decays,
            warnings_issued: state.warnings_issued,
            kicks_issued: state.kicks_issued,
            bans_issued: state.bans_issued,
            audit_log: state.audit_log.clone(),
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
        if stored.players.len() > MAX_MONITORED_PLAYERS
            || stored.audit_log.len() > MAX_AUDIT_ENTRIES
        {
            return Err("persisted anticheat limits exceeded".to_owned());
        }
        let mut players = BTreeMap::new();
        for entry in stored.players {
            if !valid_name(&entry.name) || entry.highest_action > 3 {
                return Err("invalid persisted player state".to_owned());
            }
            players.insert(
                entry.player,
                PlayerState {
                    name: entry.name,
                    vl: entry.vl,
                    last_violation_ms: entry.last_violation_ms,
                    last_decay_ms: entry.last_decay_ms,
                    highest_action: entry.highest_action,
                    total_events: entry.total_events,
                },
            );
        }
        let mut state = self.lock();
        state.players = players;
        state.check_counts = stored.check_counts;
        state.alerts_enabled = stored.alerts_enabled;
        state.total_decays = stored.total_decays;
        state.warnings_issued = stored.warnings_issued;
        state.kicks_issued = stored.kicks_issued;
        state.bans_issued = stored.bans_issued;
        state.audit_log = stored.audit_log;
        state.pending_alerts.clear();
        state.activity.clear();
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

    #[must_use]
    pub fn config(&self) -> AnticheatConfig {
        self.lock().config.clone()
    }

    pub fn set_config(&self, config: AnticheatConfig) -> Result<(), AnticheatError> {
        if !config.validate() {
            return Err(AnticheatError::InvalidConfig);
        }
        let mut state = self.lock();
        state.config = config;
        state.revision = state.revision.saturating_add(1);
        Ok(())
    }

    pub fn evaluate_movement(
        &self,
        observation: &MovementObservation,
    ) -> Result<Vec<CheckKind>, AnticheatError> {
        if !non_negative_finite(observation.horizontal_distance)
            || !non_negative_finite(observation.fall_distance)
        {
            return Err(AnticheatError::InvalidObservation);
        }
        if observation.exempt {
            return Ok(Vec::new());
        }
        let config = self.lock().config.clone();
        let mut violations = Vec::new();
        if observation.delta_ms > 0 {
            let speed = observation.horizontal_distance * 1000.0 / observation.delta_ms as f64;
            if speed > config.max_speed_bps {
                violations.push(CheckKind::Speed);
            }
        }
        if observation.airborne_ticks > config.max_airborne_ticks {
            violations.push(CheckKind::Fly);
        }
        if observation.client_on_ground && observation.fall_distance >= config.min_fall_distance {
            violations.push(CheckKind::NoFall);
        }
        if observation.timer_window_ms > 0 {
            let expected = (observation.timer_window_ms / 50).max(1) as f64;
            let threshold = expected * config.max_timer_ratio;
            if f64::from(observation.timer_packets) > threshold {
                violations.push(CheckKind::Timer);
            }
        }
        if observation.window_ms > 0 {
            let rate = f64::from(observation.packets) * 1000.0 / observation.window_ms as f64;
            if rate > config.max_packets_per_sec {
                violations.push(CheckKind::PacketFlood);
            }
        }
        Ok(violations)
    }

    pub fn evaluate_combat(
        &self,
        observation: &CombatObservation,
    ) -> Result<Vec<CheckKind>, AnticheatError> {
        if !non_negative_finite(observation.distance) || !non_negative_finite(observation.angle_deg)
        {
            return Err(AnticheatError::InvalidObservation);
        }
        if observation.exempt {
            return Ok(Vec::new());
        }
        let config = self.lock().config.clone();
        let mut violations = Vec::new();
        if observation.distance > config.max_reach {
            violations.push(CheckKind::Reach);
        }
        if observation.angle_deg > config.max_killaura_angle_deg {
            violations.push(CheckKind::Killaura);
        }
        if observation.window_ms > 0 {
            let cps = f64::from(observation.clicks) * 1000.0 / observation.window_ms as f64;
            if cps > config.max_cps {
                violations.push(CheckKind::AutoClicker);
            }
        }
        Ok(violations)
    }

    pub fn observe_movement(
        &self,
        player: PlayerId,
        name: &str,
        observation: &MovementObservation,
        now_ms: u64,
    ) -> Result<ViolationOutcome, AnticheatError> {
        let checks = self.evaluate_movement(observation)?;
        self.record_violations(player, name, &checks, now_ms)
    }

    pub fn observe_combat(
        &self,
        player: PlayerId,
        name: &str,
        observation: &CombatObservation,
        now_ms: u64,
    ) -> Result<ViolationOutcome, AnticheatError> {
        let checks = self.evaluate_combat(observation)?;
        self.record_violations(player, name, &checks, now_ms)
    }

    pub fn record_violations(
        &self,
        player: PlayerId,
        name: &str,
        checks: &[CheckKind],
        now_ms: u64,
    ) -> Result<ViolationOutcome, AnticheatError> {
        if !valid_name(name) {
            return Err(AnticheatError::InvalidName);
        }
        let mut state = self.lock();
        if !state.players.contains_key(&player) && state.players.len() >= MAX_MONITORED_PLAYERS {
            return Err(AnticheatError::PlayerLimitReached);
        }
        let added_vl: u32 = checks.iter().map(|check| check.weight()).sum();
        let alerts_enabled = state.alerts_enabled;
        let config = state.config.clone();
        let (vl, player_name, action, decayed) = {
            let entry = state.players.entry(player).or_insert_with(|| PlayerState {
                name: name.to_owned(),
                vl: 0,
                last_violation_ms: now_ms,
                last_decay_ms: now_ms,
                highest_action: 0,
                total_events: 0,
            });
            entry.name = name.to_owned();
            let mut decayed = 0u32;
            if now_ms > entry.last_decay_ms {
                let intervals = (now_ms - entry.last_decay_ms) / config.decay_interval_ms;
                if intervals > 0 {
                    let decay = intervals
                        .saturating_mul(u64::from(config.decay_amount))
                        .min(u64::from(entry.vl));
                    entry.vl -= decay as u32;
                    decayed = decay as u32;
                    entry.last_decay_ms = entry
                        .last_decay_ms
                        .saturating_add(intervals.saturating_mul(config.decay_interval_ms));
                }
            }
            let mut action = None;
            if !checks.is_empty() {
                entry.vl = entry.vl.saturating_add(added_vl);
                entry.last_violation_ms = now_ms;
                entry.total_events = entry.total_events.saturating_add(checks.len() as u64);
                let desired_rank = if entry.vl >= config.ban_at {
                    ProgressiveAction::Ban.rank()
                } else if entry.vl >= config.kick_at {
                    ProgressiveAction::Kick.rank()
                } else if entry.vl >= config.warn_at {
                    ProgressiveAction::Warn.rank()
                } else {
                    0
                };
                if desired_rank > entry.highest_action {
                    entry.highest_action = desired_rank;
                    action = match desired_rank {
                        1 => Some(ProgressiveAction::Warn),
                        2 => Some(ProgressiveAction::Kick),
                        3 => Some(ProgressiveAction::Ban),
                        _ => None,
                    };
                }
            }
            (entry.vl, entry.name.clone(), action, decayed)
        };
        let mut alerted = false;
        if decayed > 0 {
            state.total_decays = state.total_decays.saturating_add(u64::from(decayed));
        }
        if !checks.is_empty() {
            match action {
                Some(ProgressiveAction::Warn) => {
                    state.warnings_issued = state.warnings_issued.saturating_add(1);
                }
                Some(ProgressiveAction::Kick) => {
                    state.kicks_issued = state.kicks_issued.saturating_add(1);
                }
                Some(ProgressiveAction::Ban) => {
                    state.bans_issued = state.bans_issued.saturating_add(1);
                }
                None => {}
            }
            for check in checks {
                state.check_counts[check.index()] =
                    state.check_counts[check.index()].saturating_add(1);
            }
            state.revision = state.revision.saturating_add(1);
        }
        if !checks.is_empty() && alerts_enabled {
            let alert = AlertRecord {
                player: player.0,
                name: player_name,
                checks: checks.to_vec(),
                vl,
                action,
                timestamp_ms: now_ms,
            };
            if state.pending_alerts.len() >= MAX_PENDING_ALERTS {
                state.pending_alerts.remove(0);
            }
            state.pending_alerts.push(alert);
            alerted = true;
        }
        drop(state);
        if !checks.is_empty() {
            self.persist_state_async();
        }
        Ok(ViolationOutcome {
            player: player.0,
            vl,
            added_vl,
            decayed_vl: decayed,
            violations: checks.len(),
            checks: checks.to_vec(),
            action,
            alerted,
        })
    }

    pub fn set_alerts(&self, enabled: bool) -> bool {
        let mut state = self.lock();
        if state.alerts_enabled != enabled {
            state.alerts_enabled = enabled;
            state.revision = state.revision.saturating_add(1);
        }
        let current = state.alerts_enabled;
        drop(state);
        self.persist_state_async();
        current
    }

    #[must_use]
    pub fn alerts_enabled(&self) -> bool {
        self.lock().alerts_enabled
    }

    #[must_use]
    pub fn pending_alerts(&self) -> Vec<AlertRecord> {
        self.lock().pending_alerts.clone()
    }

    #[must_use]
    pub fn take_alerts(&self) -> Vec<AlertRecord> {
        let mut state = self.lock();
        let alerts = std::mem::take(&mut state.pending_alerts);
        if !alerts.is_empty() {
            state.revision = state.revision.saturating_add(1);
        }
        drop(state);
        if !alerts.is_empty() {
            self.persist_state_async();
        }
        alerts
    }

    #[must_use]
    pub fn player_status(&self, player: PlayerId) -> Option<PlayerViolationView> {
        let state = self.lock();
        let entry = state.players.get(&player)?;
        let highest_action = match entry.highest_action {
            1 => Some(ProgressiveAction::Warn),
            2 => Some(ProgressiveAction::Kick),
            3 => Some(ProgressiveAction::Ban),
            _ => None,
        };
        Some(PlayerViolationView {
            player: player.0,
            name: entry.name.clone(),
            vl: entry.vl,
            highest_action,
            total_events: entry.total_events,
        })
    }

    pub fn decay_player(&self, player: PlayerId, now_ms: u64) -> u32 {
        let mut state = self.lock();
        let config = state.config.clone();
        let Some(entry) = state.players.get_mut(&player) else {
            return 0;
        };
        if now_ms <= entry.last_decay_ms {
            return 0;
        }
        let intervals = (now_ms - entry.last_decay_ms) / config.decay_interval_ms;
        if intervals == 0 {
            return 0;
        }
        let decay = intervals
            .saturating_mul(u64::from(config.decay_amount))
            .min(u64::from(entry.vl));
        entry.vl -= decay as u32;
        entry.last_decay_ms = entry
            .last_decay_ms
            .saturating_add(intervals.saturating_mul(config.decay_interval_ms));
        if decay > 0 {
            state.total_decays = state.total_decays.saturating_add(decay);
            state.revision = state.revision.saturating_add(1);
        }
        drop(state);
        if decay > 0 {
            self.persist_state_async();
        }
        decay as u32
    }

    #[must_use]
    pub fn reset_player(&self, player: PlayerId) -> bool {
        let mut state = self.lock();
        let removed = state.players.remove(&player).is_some();
        state.activity.remove(&player);
        if removed {
            state.revision = state.revision.saturating_add(1);
        }
        drop(state);
        if removed {
            self.persist_state_async();
        }
        removed
    }

    /// Records an audit entry and performs the progressive or manual staff action.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_action(
        &self,
        server: &mut dyn ServerContext,
        player: PlayerId,
        name: &str,
        action: ProgressiveAction,
        vl: u32,
        checks: &[CheckKind],
        timestamp_ms: u64,
        manual: bool,
        reason: Option<String>,
    ) {
        let entry = AuditEntry {
            timestamp_ms,
            player: player.0,
            name: name.to_owned(),
            action,
            vl,
            checks: checks.to_vec(),
            manual,
            reason: reason.clone(),
        };
        {
            let mut state = self.lock();
            if state.audit_log.len() >= MAX_AUDIT_ENTRIES {
                state.audit_log.remove(0);
            }
            state.audit_log.push(entry);
            state.revision = state.revision.saturating_add(1);
        }
        self.persist_state_async();
        let detail = reason.unwrap_or_else(|| {
            if checks.is_empty() {
                format!("VL={vl}")
            } else {
                let names: Vec<&str> = checks.iter().map(|check| check.as_str()).collect();
                format!("checks={} VL={vl}", names.join("+"))
            }
        });
        match action {
            ProgressiveAction::Warn => {
                let text = Component::text(format!("[Anticheat] Warning: {detail}"));
                let _ = server.with_player(player, &mut |p| p.send_component(&text));
            }
            ProgressiveAction::Kick => {
                let text = Component::text(format!("[Anticheat] Kicked: {detail}"));
                let _ = server.with_player(player, &mut |p| p.kick(&text));
            }
            ProgressiveAction::Ban => {
                let ban = BanEntry {
                    target: name.to_owned(),
                    reason: Some(detail.clone()),
                    created_epoch_secs: timestamp_ms / 1_000,
                    expires_epoch_secs: None,
                    source: PLUGIN_NAME.to_owned(),
                };
                server.ban_list_mut().add_ban(ban);
                let text = Component::text(format!("[Anticheat] Banned: {detail}"));
                let _ = server.with_player(player, &mut |p| p.kick(&text));
            }
        }
    }

    #[must_use]
    pub fn audit_log(&self) -> Vec<AuditEntry> {
        self.lock().audit_log.clone()
    }

    #[allow(clippy::too_many_arguments)]
    fn record_audit_only(
        &self,
        player: PlayerId,
        name: &str,
        action: ProgressiveAction,
        vl: u32,
        checks: &[CheckKind],
        timestamp_ms: u64,
        manual: bool,
        reason: Option<String>,
    ) -> AuditEntry {
        let entry = AuditEntry {
            timestamp_ms,
            player: player.0,
            name: name.to_owned(),
            action,
            vl,
            checks: checks.to_vec(),
            manual,
            reason,
        };
        let mut state = self.lock();
        if state.audit_log.len() >= MAX_AUDIT_ENTRIES {
            state.audit_log.remove(0);
        }
        state.audit_log.push(entry.clone());
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        entry
    }

    #[allow(clippy::too_many_arguments)]
    fn notify_staff(
        &self,
        server: &mut dyn ServerContext,
        player: PlayerId,
        name: &str,
        checks: &[CheckKind],
        vl: u32,
        alerted: bool,
        _timestamp_ms: u64,
    ) {
        if !alerted {
            return;
        }
        let check_names: Vec<&str> = checks.iter().map(|check| check.as_str()).collect();
        let text = Component::text(format!(
            "[Anticheat] {name} failed {} (VL={vl})",
            check_names.join("+")
        ));
        let ids = server.online_player_ids();
        for id in ids {
            if id == player {
                continue;
            }
            if server.permissions().has_permission(id, STAFF_PERMISSION) {
                let _ = server.with_player(id, &mut |staff| staff.send_component(&text));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn observe_movement_enforced(
        &self,
        server: &mut dyn ServerContext,
        player: PlayerId,
        name: &str,
        observation: &MovementObservation,
        now_ms: u64,
    ) -> Result<ViolationOutcome, AnticheatError> {
        let outcome = self.observe_movement(player, name, observation, now_ms)?;
        if !outcome.checks.is_empty() {
            self.notify_staff(
                server,
                player,
                name,
                &outcome.checks,
                outcome.vl,
                outcome.alerted,
                now_ms,
            );
        }
        if let Some(action) = outcome.action {
            self.apply_action(
                server,
                player,
                name,
                action,
                outcome.vl,
                &outcome.checks,
                now_ms,
                false,
                None,
            );
        }
        Ok(outcome)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn observe_combat_enforced(
        &self,
        server: &mut dyn ServerContext,
        player: PlayerId,
        name: &str,
        observation: &CombatObservation,
        now_ms: u64,
    ) -> Result<ViolationOutcome, AnticheatError> {
        let outcome = self.observe_combat(player, name, observation, now_ms)?;
        if !outcome.checks.is_empty() {
            self.notify_staff(
                server,
                player,
                name,
                &outcome.checks,
                outcome.vl,
                outcome.alerted,
                now_ms,
            );
        }
        if let Some(action) = outcome.action {
            self.apply_action(
                server,
                player,
                name,
                action,
                outcome.vl,
                &outcome.checks,
                now_ms,
                false,
                None,
            );
        }
        Ok(outcome)
    }

    pub fn hook_player_move_at(
        &self,
        server: &mut dyn ServerContext,
        player: PlayerId,
        from: &Location,
        to: &Location,
        now_ms: u64,
    ) -> Result<Option<ViolationOutcome>, AnticheatError> {
        let mut player_info: Option<(String, bool)> = None;
        let _ = server.with_player(player, &mut |p| {
            let exempt = matches!(p.game_mode(), GameMode::Creative | GameMode::Spectator)
                || p.allow_flight();
            player_info = Some((p.name().to_owned(), exempt));
        });
        let Some((name, exempt)) = player_info else {
            return Ok(None);
        };
        let dx = to.x - from.x;
        let dz = to.z - from.z;
        let horizontal_distance = (dx * dx + dz * dz).sqrt();
        let (delta_ms, packets) = {
            let mut state = self.lock();
            let entry = state.activity.entry(player).or_default();
            if now_ms.saturating_sub(entry.window_start_ms) >= 1_000 || entry.window_start_ms == 0 {
                entry.window_start_ms = now_ms;
                entry.move_packets = 0;
                entry.attack_clicks = 0;
            }
            let delta = entry
                .last_move_ms
                .map(|last| now_ms.saturating_sub(last))
                .unwrap_or(0);
            entry.last_move_ms = Some(now_ms);
            entry.move_packets = entry.move_packets.saturating_add(1);
            (delta, entry.move_packets)
        };
        let observation = MovementObservation {
            horizontal_distance,
            delta_ms,
            airborne_ticks: 0,
            fall_distance: 0.0,
            client_on_ground: true,
            packets,
            window_ms: 1_000,
            timer_packets: packets,
            timer_window_ms: 1_000,
            exempt,
        };
        self.observe_movement_enforced(server, player, &name, &observation, now_ms)
            .map(Some)
    }

    pub fn hook_attack_at(
        &self,
        server: &mut dyn ServerContext,
        player: PlayerId,
        target: BlockPos,
        now_ms: u64,
    ) -> Result<Option<ViolationOutcome>, AnticheatError> {
        let mut info: Option<(String, Location, bool)> = None;
        let _ = server.with_player(player, &mut |p| {
            let exempt = matches!(p.game_mode(), GameMode::Creative | GameMode::Spectator);
            info = Some((p.name().to_owned(), p.location(), exempt));
        });
        let Some((name, location, exempt)) = info else {
            return Ok(None);
        };
        let clicks = {
            let mut state = self.lock();
            let entry = state.activity.entry(player).or_default();
            if now_ms.saturating_sub(entry.window_start_ms) >= 1_000 || entry.window_start_ms == 0 {
                entry.window_start_ms = now_ms;
                entry.move_packets = 0;
                entry.attack_clicks = 0;
            }
            entry.attack_clicks = entry.attack_clicks.saturating_add(1);
            entry.attack_clicks
        };
        let target_x = f64::from(target.x) + 0.5;
        let target_y = f64::from(target.y) + 0.5;
        let target_z = f64::from(target.z) + 0.5;
        let eye = location;
        let dx = target_x - eye.x;
        let dy = target_y - (eye.y + 1.62);
        let dz = target_z - eye.z;
        let distance = (dx * dx + dy * dy + dz * dz).sqrt();
        let yaw = f64::from(eye.yaw).to_radians();
        let pitch = f64::from(eye.pitch).to_radians();
        let look_x = -yaw.sin() * pitch.cos();
        let look_y = -pitch.sin();
        let look_z = yaw.cos() * pitch.cos();
        let norm = distance.max(0.0001);
        let dot = ((dx * look_x + dy * look_y + dz * look_z) / norm).clamp(-1.0, 1.0);
        let angle_deg = dot.acos().to_degrees();
        let observation = CombatObservation {
            distance,
            angle_deg,
            clicks,
            window_ms: 1_000,
            exempt,
        };
        self.observe_combat_enforced(server, player, &name, &observation, now_ms)
            .map(Some)
    }

    pub fn clear_activity(&self, player: PlayerId) {
        self.lock().activity.remove(&player);
    }

    pub fn hook_packet_at(
        &self,
        server: &mut dyn ServerContext,
        player: PlayerId,
        now_ms: u64,
    ) -> Result<Option<ViolationOutcome>, AnticheatError> {
        let mut info: Option<(String, bool)> = None;
        let _ = server.with_player(player, &mut |p| {
            let exempt = matches!(p.game_mode(), GameMode::Creative | GameMode::Spectator);
            info = Some((p.name().to_owned(), exempt));
        });
        let Some((name, exempt)) = info else {
            return Ok(None);
        };
        let packets = {
            let mut state = self.lock();
            let entry = state.activity.entry(player).or_default();
            if now_ms.saturating_sub(entry.window_start_ms) >= 1_000 || entry.window_start_ms == 0 {
                entry.window_start_ms = now_ms;
                entry.move_packets = 0;
                entry.attack_clicks = 0;
            }
            entry.move_packets = entry.move_packets.saturating_add(1);
            entry.move_packets
        };
        let observation = MovementObservation {
            horizontal_distance: 0.0,
            delta_ms: 0,
            airborne_ticks: 0,
            fall_distance: 0.0,
            client_on_ground: true,
            packets,
            window_ms: 1_000,
            timer_packets: 0,
            timer_window_ms: 0,
            exempt,
        };
        self.observe_movement_enforced(server, player, &name, &observation, now_ms)
            .map(Some)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn apply_manual_action(
        &self,
        server: &mut dyn ServerContext,
        player: PlayerId,
        name: &str,
        action: ProgressiveAction,
        reason: Option<String>,
        now_ms: u64,
    ) {
        let _ = self.record_audit_only(player, name, action, 0, &[], now_ms, true, reason.clone());
        let detail = reason.unwrap_or_else(|| "manual staff action".to_owned());
        match action {
            ProgressiveAction::Warn => {
                let text = Component::text(format!("[Anticheat] Warning: {detail}"));
                let _ = server.with_player(player, &mut |p| p.send_component(&text));
            }
            ProgressiveAction::Kick => {
                let text = Component::text(format!("[Anticheat] Kicked: {detail}"));
                let _ = server.with_player(player, &mut |p| p.kick(&text));
            }
            ProgressiveAction::Ban => {
                let ban = BanEntry {
                    target: name.to_owned(),
                    reason: Some(detail.clone()),
                    created_epoch_secs: now_ms / 1_000,
                    expires_epoch_secs: None,
                    source: PLUGIN_NAME.to_owned(),
                };
                server.ban_list_mut().add_ban(ban);
                let text = Component::text(format!("[Anticheat] Banned: {detail}"));
                let _ = server.with_player(player, &mut |p| p.kick(&text));
            }
        }
    }

    #[must_use]
    pub fn check_counts(&self) -> Vec<(CheckKind, u64)> {
        let state = self.lock();
        CheckKind::ALL
            .into_iter()
            .map(|check| (check, state.check_counts[check.index()]))
            .collect()
    }

    #[must_use]
    pub fn panel_snapshot(&self) -> AnticheatPanelSnapshot {
        let state = self.lock();
        let mut total_violations = 0u64;
        let mut movement_violations = 0u64;
        let mut combat_violations = 0u64;
        for check in CheckKind::ALL {
            let count = state.check_counts[check.index()];
            total_violations = total_violations.saturating_add(count);
            if check.is_movement() {
                movement_violations = movement_violations.saturating_add(count);
            } else {
                combat_violations = combat_violations.saturating_add(count);
            }
        }
        AnticheatPanelSnapshot {
            plugin: PLUGIN_NAME.to_owned(),
            monitored_players: state.players.len(),
            total_violations,
            movement_violations,
            combat_violations,
            total_decays: state.total_decays,
            warnings_issued: state.warnings_issued,
            kicks_issued: state.kicks_issued,
            bans_issued: state.bans_issued,
            alerts_enabled: state.alerts_enabled,
            pending_alerts: state.pending_alerts.len(),
            audit_entries: state.audit_log.len(),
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
                "checks: total={} movement={} combat={}",
                snapshot.total_violations, snapshot.movement_violations, snapshot.combat_violations
            ),
            format!(
                "actions: warn={} kick={} ban={} decay={}",
                snapshot.warnings_issued,
                snapshot.kicks_issued,
                snapshot.bans_issued,
                snapshot.total_decays
            ),
        ];
        PanelDescriptor::new(PLUGIN_NAME, Component::text("Sunrise AntiCheat"))
            .with_revision(snapshot.revision)
            .with_widgets(vec![
                PanelWidget::metric("monitored_players", snapshot.monitored_players as f64),
                PanelWidget::metric("total_violations", snapshot.total_violations as f64),
                PanelWidget::metric("movement_violations", snapshot.movement_violations as f64),
                PanelWidget::metric("combat_violations", snapshot.combat_violations as f64),
                PanelWidget::metric("warnings_issued", snapshot.warnings_issued as f64),
                PanelWidget::metric("kicks_issued", snapshot.kicks_issued as f64),
                PanelWidget::metric("bans_issued", snapshot.bans_issued as f64),
                PanelWidget::metric("pending_alerts", snapshot.pending_alerts as f64),
                PanelWidget::metric("audit_entries", snapshot.audit_entries as f64),
                PanelWidget::log(lines),
            ])
    }
}

pub fn plugin_meta() -> PluginMeta {
    PluginMeta::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION")).with_api_version(ApiVersion::new(8, 0))
}

pub struct SunriseAnticheatPlugin {
    meta: PluginMeta,
    service: Arc<AnticheatService>,
}

impl SunriseAnticheatPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self::with_service(Arc::new(AnticheatService::new()))
    }

    #[must_use]
    pub fn with_service(service: Arc<AnticheatService>) -> Self {
        Self {
            meta: plugin_meta(),
            service,
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<AnticheatService> {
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

impl Default for SunriseAnticheatPlugin {
    fn default() -> Self {
        Self::new()
    }
}

fn resolve_player(server: &dyn ServerContext, raw: &str) -> Option<PlayerId> {
    if let Ok(id) = raw.trim().parse::<u128>() {
        return Some(PlayerId::new(id));
    }
    server.player_by_name(raw.trim())
}

fn parse_toggle(raw: Option<&String>, current: bool) -> Result<bool, AnticheatError> {
    match raw
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        None => Ok(!current),
        Some("on" | "true" | "enable" | "1") => Ok(true),
        Some("off" | "false" | "disable" | "0") => Ok(false),
        Some(_) => Err(AnticheatError::InvalidToggle),
    }
}

fn handle_ac_command(
    service: &AnticheatService,
    ctx: &CommandContext<'_>,
    server: &mut dyn ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(sub) = ctx.args.first().map(String::as_str) else {
        let usage = format!(
            "{AC_PREFIX} Usage: /ac <status|vl|reset|alerts|alerts-list|takealerts|warn|kick|ban|audit|reload|export>"
        );
        sink.send_message(&usage);
        return CommandResult::Usage(usage);
    };
    let staff_only = matches!(
        sub,
        "status" | "vl" | "alerts-list" | "alertslist" | "audit"
    );
    let required = if staff_only {
        STAFF_PERMISSION
    } else {
        ADMIN_PERMISSION
    };
    if !ctx.actor.has_permission(server.permissions(), required) {
        let message = format!("{AC_PREFIX} You do not have permission to use /ac {sub}.");
        sink.send_message(&message);
        return CommandResult::Denied(message);
    }
    match sub {
        "status" => {
            let snapshot = service.panel_snapshot();
            let message = format!(
                "{AC_PREFIX} players={} violations={} (movement={}, combat={}) alerts={} pending={}",
                snapshot.monitored_players,
                snapshot.total_violations,
                snapshot.movement_violations,
                snapshot.combat_violations,
                snapshot.alerts_enabled,
                snapshot.pending_alerts
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "vl" => {
            let Some(raw) = ctx.args.get(1) else {
                let usage = format!("{AC_PREFIX} Usage: /ac vl <player>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let Some(target) = resolve_player(server, raw) else {
                let message = format!("{AC_PREFIX} Player '{raw}' was not found.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let message = match service.player_status(target) {
                Some(view) => format!(
                    "{AC_PREFIX} {} has VL {} (events={}, highest action={}).",
                    view.name,
                    view.vl,
                    view.total_events,
                    view.highest_action
                        .map_or("none", ProgressiveAction::as_str)
                ),
                None => format!("{AC_PREFIX} {} has no recorded violations.", target.0),
            };
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "reset" => {
            let Some(raw) = ctx.args.get(1) else {
                let usage = format!("{AC_PREFIX} Usage: /ac reset <player>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let Some(target) = resolve_player(server, raw) else {
                let message = format!("{AC_PREFIX} Player '{raw}' was not found.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let removed = service.reset_player(target);
            let message = if removed {
                format!("{AC_PREFIX} Reset violations for {raw}.")
            } else {
                format!("{AC_PREFIX} No violations recorded for {raw}.")
            };
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "alerts" => match parse_toggle(ctx.args.get(1), service.alerts_enabled()) {
            Ok(enabled) => {
                let enabled = service.set_alerts(enabled);
                let message = format!(
                    "{AC_PREFIX} Staff alerts are now {}.",
                    if enabled { "enabled" } else { "disabled" }
                );
                sink.send_message(&message);
                CommandResult::Ok(Some(message))
            }
            Err(err) => {
                let message = format!("{AC_PREFIX} {err}");
                sink.send_message(&message);
                CommandResult::Error(message)
            }
        },
        "alerts-list" | "alertslist" => {
            let alerts = service.pending_alerts();
            let message = if alerts.is_empty() {
                format!("{AC_PREFIX} No pending staff alerts.")
            } else {
                let lines: Vec<String> = alerts
                    .iter()
                    .map(|alert| {
                        let checks: Vec<&str> =
                            alert.checks.iter().map(|check| check.as_str()).collect();
                        format!(
                            "{} VL={} checks={} action={}",
                            alert.name,
                            alert.vl,
                            checks.join("+"),
                            alert.action.map_or("none", ProgressiveAction::as_str)
                        )
                    })
                    .collect();
                format!("{AC_PREFIX} Pending alerts: {}", lines.join(" | "))
            };
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "takealerts" => {
            let alerts = service.take_alerts();
            let message = format!("{AC_PREFIX} Delivered {} alert(s).", alerts.len());
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "warn" | "kick" | "ban" => {
            let Some(raw) = ctx.args.get(1) else {
                let usage = format!("{AC_PREFIX} Usage: /ac {sub} <player> [reason]");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let Some(target) = resolve_player(server, raw) else {
                let message = format!("{AC_PREFIX} Player '{raw}' was not found.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let target_name = server
                .offline_player(target)
                .and_then(|player| player.name().map(str::to_owned))
                .unwrap_or_else(|| raw.clone());
            let reason_raw = ctx
                .args
                .iter()
                .skip(2)
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            let reason = if reason_raw.trim().is_empty() {
                None
            } else {
                Some(reason_raw.trim().to_owned())
            };
            let action = match sub {
                "warn" => ProgressiveAction::Warn,
                "kick" => ProgressiveAction::Kick,
                _ => ProgressiveAction::Ban,
            };
            service.apply_manual_action(
                server,
                target,
                &target_name,
                action,
                reason,
                current_millis(),
            );
            let message = format!(
                "{AC_PREFIX} Applied {} to {} (audited).",
                action.as_str(),
                target_name
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "audit" => {
            let limit = ctx
                .args
                .get(1)
                .and_then(|raw| raw.parse::<usize>().ok())
                .unwrap_or(20)
                .clamp(1, MAX_AUDIT_ENTRIES);
            let entries = service.audit_log();
            let start = entries.len().saturating_sub(limit);
            let message = if entries.is_empty() {
                format!("{AC_PREFIX} No audited actions.")
            } else {
                let lines: Vec<String> = entries[start..]
                    .iter()
                    .map(|entry| {
                        format!(
                            "{} {} action={} vl={} manual={} reason={}",
                            entry.timestamp_ms,
                            entry.name,
                            entry.action.as_str(),
                            entry.vl,
                            entry.manual,
                            entry.reason.as_deref().unwrap_or("none")
                        )
                    })
                    .collect();
                format!("{AC_PREFIX} Audit: {}", lines.join(" | "))
            };
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "reload" => {
            let store = ScopedConfigStore::new(server.config(), PLUGIN_NAME);
            match service.reload_config(&store) {
                Ok(config) => {
                    let message = format!(
                        "{AC_PREFIX} Reloaded {CONFIG_PATH} (warn_at={}, kick_at={}, ban_at={})",
                        config.warn_at, config.kick_at, config.ban_at
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{AC_PREFIX} Reload failed: {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "export" => {
            let json = service.panel_snapshot_json();
            let message = format!(
                "{AC_PREFIX} Exported {} bytes of snapshot data.",
                json.len()
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(json))
        }
        other => {
            let message = format!("{AC_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&message);
            CommandResult::Usage(message)
        }
    }
}

fn register_events(ctx: &mut PluginContext<'_>, service: Arc<AnticheatService>) {
    let move_service = Arc::clone(&service);
    ctx.subscribe::<PlayerMoveEvent>(EventPriority::Normal, move |event, server| {
        if event.cancelled {
            return;
        }
        let _ = move_service.hook_player_move_at(
            server,
            event.player,
            &event.from,
            &event.to,
            current_millis(),
        );
    });
    let packet_service = Arc::clone(&service);
    ctx.subscribe::<sunrise_plugin_sdk::events::player::PluginMessageEvent>(
        EventPriority::Normal,
        move |event, server| {
            let _ = packet_service.hook_packet_at(server, event.player, current_millis());
        },
    );
    let attack_service = Arc::clone(&service);
    ctx.subscribe::<EntityDamageByEntityEvent>(EventPriority::Normal, move |event, server| {
        if event.cancelled {
            return;
        }
        if let Some(attacker) = server.player_by_entity(event.damager_id) {
            let _ = attack_service.hook_attack_at(server, attacker, event.pos, current_millis());
        }
    });
    let quit_service = Arc::clone(&service);
    ctx.subscribe::<PlayerQuitEvent>(EventPriority::Normal, move |event, _server| {
        quit_service.clear_activity(event.player);
    });
}

impl Plugin for SunriseAnticheatPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let config_result = {
            let store = ctx.config();
            let loaded = load_config(&store);
            if !store.exists(CONFIG_PATH) {
                let config = AnticheatConfig::default();
                save_config(&store, &config)?;
                Ok(config)
            } else {
                loaded
            }
        };
        match config_result {
            Ok(config) => {
                if let Err(err) = self.service.set_config(config) {
                    ctx.logger().warn(
                        PLUGIN_NAME,
                        &format!("failed to apply config, using defaults: {err}"),
                    );
                }
            }
            Err(err) => ctx.logger().warn(
                PLUGIN_NAME,
                &format!("failed to load config, using defaults: {err}"),
            ),
        }
        self.service.set_data_dir(ctx.data_dir());
        if let Err(err) = self.service.load_state() {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to load state: {err}"));
        }
        let service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("ac")
                .alias("anticheat")
                .description("Inspect and manage anticheat violations")
                .usage("/ac <status|vl|reset|alerts|alerts-list|takealerts|warn|kick|ban|audit|reload|export>")
                .subcommand(CommandSpec::new("status").permission(STAFF_PERMISSION))
                .subcommand(CommandSpec::new("vl").permission(STAFF_PERMISSION).arg(ArgSpec::required("player")))
                .subcommand(CommandSpec::new("reset").permission(ADMIN_PERMISSION).arg(ArgSpec::required("player")))
                .subcommand(CommandSpec::new("alerts").permission(ADMIN_PERMISSION).arg(ArgSpec::optional("toggle")))
                .subcommand(CommandSpec::new("alerts-list").permission(STAFF_PERMISSION))
                .subcommand(CommandSpec::new("takealerts").permission(ADMIN_PERMISSION))
                .subcommand(
                    CommandSpec::new("warn").permission(ADMIN_PERMISSION)
                        .arg(ArgSpec::required("player"))
                        .arg(ArgSpec::optional("reason")),
                )
                .subcommand(
                    CommandSpec::new("kick").permission(ADMIN_PERMISSION)
                        .arg(ArgSpec::required("player"))
                        .arg(ArgSpec::optional("reason")),
                )
                .subcommand(
                    CommandSpec::new("ban").permission(ADMIN_PERMISSION)
                        .arg(ArgSpec::required("player"))
                        .arg(ArgSpec::optional("reason")),
                )
                .subcommand(CommandSpec::new("audit").permission(STAFF_PERMISSION).arg(ArgSpec::optional("limit")))
                .subcommand(CommandSpec::new("reload").permission(ADMIN_PERMISSION))
                .subcommand(CommandSpec::new("export").permission(ADMIN_PERMISSION)),
            Box::new(move |command_ctx, server, sink| {
                handle_ac_command(&service, command_ctx, server, sink)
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

    use sunrise_plugin_sdk::identity::WorldId;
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

    fn movement() -> MovementObservation {
        MovementObservation {
            horizontal_distance: 0.3,
            delta_ms: 50,
            airborne_ticks: 0,
            fall_distance: 0.0,
            client_on_ground: true,
            packets: 10,
            window_ms: 1000,
            timer_packets: 20,
            timer_window_ms: 1000,
            exempt: false,
        }
    }

    fn combat() -> CombatObservation {
        CombatObservation {
            distance: 2.0,
            angle_deg: 10.0,
            clicks: 5,
            window_ms: 1000,
            exempt: false,
        }
    }

    #[test]
    fn movement_checks_boundaries() {
        let service = AnticheatService::new();
        assert!(ok(service.evaluate_movement(&movement())).is_empty());

        let mut speed = movement();
        speed.horizontal_distance = 10.0;
        assert_eq!(
            ok(service.evaluate_movement(&speed)),
            vec![CheckKind::Speed]
        );

        let mut fly = movement();
        fly.airborne_ticks = DEFAULT_MAX_AIRBORNE_TICKS + 1;
        assert_eq!(ok(service.evaluate_movement(&fly)), vec![CheckKind::Fly]);

        let mut nofall = movement();
        nofall.fall_distance = DEFAULT_MIN_FALL_DISTANCE;
        nofall.client_on_ground = true;
        assert_eq!(
            ok(service.evaluate_movement(&nofall)),
            vec![CheckKind::NoFall]
        );
        nofall.client_on_ground = false;
        assert!(ok(service.evaluate_movement(&nofall)).is_empty());

        let mut timer = movement();
        timer.timer_packets = 26;
        assert_eq!(
            ok(service.evaluate_movement(&timer)),
            vec![CheckKind::Timer]
        );

        let mut flood = movement();
        flood.packets = 100;
        assert_eq!(
            ok(service.evaluate_movement(&flood)),
            vec![CheckKind::PacketFlood]
        );

        let mut exempt = movement();
        exempt.exempt = true;
        exempt.horizontal_distance = 50.0;
        exempt.airborne_ticks = 500;
        flood.exempt = true;
        flood.packets = 500;
        assert!(ok(service.evaluate_movement(&exempt)).is_empty());
        assert!(ok(service.evaluate_movement(&flood)).is_empty());

        let mut invalid = movement();
        invalid.horizontal_distance = -1.0;
        assert_eq!(
            service.evaluate_movement(&invalid),
            Err(AnticheatError::InvalidObservation)
        );
    }

    #[test]
    fn combat_checks_boundaries() {
        let service = AnticheatService::new();
        assert!(ok(service.evaluate_combat(&combat())).is_empty());

        let mut reach = combat();
        reach.distance = DEFAULT_MAX_REACH + 0.1;
        assert_eq!(ok(service.evaluate_combat(&reach)), vec![CheckKind::Reach]);

        let mut aura = combat();
        aura.angle_deg = DEFAULT_MAX_KILLAURA_ANGLE_DEG + 1.0;
        assert_eq!(
            ok(service.evaluate_combat(&aura)),
            vec![CheckKind::Killaura]
        );

        let mut cps = combat();
        cps.clicks = 13;
        assert_eq!(
            ok(service.evaluate_combat(&cps)),
            vec![CheckKind::AutoClicker]
        );

        let mut exempt = combat();
        exempt.exempt = true;
        exempt.distance = 100.0;
        exempt.angle_deg = 180.0;
        exempt.clicks = 100;
        assert!(ok(service.evaluate_combat(&exempt)).is_empty());

        let mut invalid = combat();
        invalid.distance = f64::NAN;
        assert_eq!(
            service.evaluate_combat(&invalid),
            Err(AnticheatError::InvalidObservation)
        );
        assert_eq!(CheckKind::from_name("cps"), Some(CheckKind::AutoClicker));
        assert_eq!(CheckKind::from_name("bogus"), None);
    }

    #[test]
    fn violation_levels_decay_and_actions() {
        let service = AnticheatService::new();
        let checks = [CheckKind::Speed];
        let mut outcome = ok(service.record_violations(player(1), "Steve", &checks, 0));
        assert_eq!(outcome.vl, 1);
        assert_eq!(outcome.action, None);
        assert!(outcome.alerted);

        for _ in 0..4 {
            outcome = ok(service.record_violations(player(1), "Steve", &checks, 100));
        }
        assert_eq!(outcome.vl, 5);
        assert_eq!(outcome.action, Some(ProgressiveAction::Warn));
        assert_eq!(service.panel_snapshot().warnings_issued, 1);

        outcome = ok(service.record_violations(player(1), "Steve", &checks, 200));
        assert_eq!(outcome.action, None);
        assert_eq!(outcome.vl, 6);

        for _ in 0..4 {
            outcome = ok(service.record_violations(player(1), "Steve", &checks, 300));
        }
        assert_eq!(outcome.vl, 10);
        assert_eq!(outcome.action, Some(ProgressiveAction::Kick));
        assert_eq!(service.panel_snapshot().kicks_issued, 1);

        for _ in 0..10 {
            outcome = ok(service.record_violations(player(1), "Steve", &checks, 400));
        }
        assert_eq!(outcome.vl, 20);
        assert_eq!(outcome.action, Some(ProgressiveAction::Ban));
        assert_eq!(service.panel_snapshot().bans_issued, 1);

        let decayed = service.decay_player(player(1), 400 + DEFAULT_DECAY_INTERVAL_MS * 5);
        assert_eq!(decayed, 5);
        let status = ok(service.player_status(player(1)).ok_or("missing player"));
        assert_eq!(status.vl, 15);
        assert_eq!(status.highest_action, Some(ProgressiveAction::Ban));
        assert_eq!(
            service.decay_player(player(1), 400 + DEFAULT_DECAY_INTERVAL_MS * 5),
            0
        );

        assert!(service.reset_player(player(1)));
        assert!(!service.reset_player(player(1)));
        assert!(service.player_status(player(1)).is_none());
        assert_eq!(
            service.record_violations(player(2), "", &checks, 0),
            Err(AnticheatError::InvalidName)
        );

        let invalid = AnticheatConfig {
            warn_at: 10,
            kick_at: 5,
            ..AnticheatConfig::default()
        };
        assert!(matches!(
            AnticheatService::with_config(invalid),
            Err(AnticheatError::InvalidConfig)
        ));
    }

    #[test]
    fn automatic_decay_applies_before_increment() {
        let service = AnticheatService::new();
        for _ in 0..5 {
            ok(service.record_violations(player(1), "Alex", &[CheckKind::Reach], 0));
        }
        let status = ok(service.player_status(player(1)).ok_or("missing player"));
        assert_eq!(status.vl, 10);
        let outcome = ok(service.record_violations(
            player(1),
            "Alex",
            &[CheckKind::Reach],
            3 * DEFAULT_DECAY_INTERVAL_MS,
        ));
        assert_eq!(outcome.decayed_vl, 3);
        assert_eq!(outcome.vl, 9);
        assert_eq!(service.panel_snapshot().total_decays, 3);
    }

    #[test]
    fn alerts_toggle_and_queue() {
        let service = AnticheatService::new();
        assert!(service.alerts_enabled());
        let outcome = ok(service.record_violations(player(1), "Steve", &[CheckKind::Speed], 0));
        assert!(outcome.alerted);
        assert_eq!(service.pending_alerts().len(), 1);
        let alerts = service.take_alerts();
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].name, "Steve");
        assert!(service.take_alerts().is_empty());

        assert!(!service.set_alerts(false));
        let outcome = ok(service.record_violations(player(1), "Steve", &[CheckKind::Speed], 10));
        assert!(!outcome.alerted);
        assert!(service.pending_alerts().is_empty());
        assert!(service.set_alerts(true));
        assert_eq!(
            parse_toggle(Some(&"maybe".to_owned()), true),
            Err(AnticheatError::InvalidToggle)
        );
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sunrise-anticheat-{tag}-{}-{}",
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
    fn crash_restart_restores_violations_alerts_and_audit() {
        use sunrise_plugin_sdk::player::MockPlayer;
        use sunrise_plugin_sdk::spatial::Location;

        let dir = temp_dir("restart");
        let service = AnticheatService::new();
        service.set_data_dir(dir.clone());
        service.set_alerts(false);
        ok(service.record_violations(player(1), "Steve", &[CheckKind::Reach], 100));
        let mut host = LiveServerHost::new();
        let world = ok(WorldId::new("overworld"));
        host.server_mut().add_player(MockPlayer::new(
            player(1),
            "Steve",
            Location::at(world, 0.0, 64.0, 0.0),
        ));
        service.apply_action(
            &mut host,
            player(1),
            "Steve",
            ProgressiveAction::Warn,
            5,
            &[CheckKind::Reach],
            200,
            true,
            Some("test".to_owned()),
        );
        service.persist_state().expect("persist");

        let restarted = AnticheatService::new();
        restarted.set_data_dir(dir.clone());
        assert!(ok(restarted.load_state()));
        assert!(!restarted.alerts_enabled());
        let status = ok(restarted.player_status(player(1)).ok_or("missing status"));
        assert_eq!(status.vl, 2);
        assert_eq!(restarted.audit_log().len(), 1);
        assert_eq!(restarted.audit_log()[0].reason.as_deref(), Some("test"));
        assert_eq!(restarted.panel_snapshot().total_violations, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn movement_packet_and_attack_hooks_record_violations() {
        use sunrise_plugin_sdk::player::MockPlayer;
        use sunrise_plugin_sdk::spatial::Location;

        let mut host = LiveServerHost::new();
        let world = ok(WorldId::new("overworld"));
        host.server_mut().add_player(MockPlayer::new(
            player(1),
            "Steve",
            Location::at(world.clone(), 0.0, 64.0, 0.0),
        ));
        let service = AnticheatService::new();
        let from = Location::at(world.clone(), 0.0, 64.0, 0.0);
        let to = Location::at(world.clone(), 20.0, 64.0, 0.0);
        let first = ok(service.hook_player_move_at(&mut host, player(1), &from, &to, 1_000))
            .expect("first move");
        assert!(first.checks.is_empty());
        let speed = ok(service.hook_player_move_at(&mut host, player(1), &from, &to, 1_050))
            .expect("second move");
        assert!(speed.checks.contains(&CheckKind::Speed));
        assert!(speed.alerted);

        host.server_mut().add_player(MockPlayer::new(
            player(2),
            "Alex",
            Location::at(world.clone(), 0.0, 64.0, 0.0),
        ));
        let mut flood = None;
        for _ in 0..81 {
            flood = Some(ok(service.hook_packet_at(&mut host, player(2), 2_000)));
        }
        let flood = flood.expect("flood result").expect("flood outcome");
        assert!(flood.checks.contains(&CheckKind::PacketFlood));

        host.server_mut().add_player(MockPlayer::new(
            player(3),
            "Dana",
            Location::at(world, 0.0, 64.0, 0.0),
        ));
        let attack =
            ok(service.hook_attack_at(&mut host, player(3), BlockPos::new(10, 64, 0), 3_000))
                .expect("attack outcome");
        assert!(attack.checks.contains(&CheckKind::Reach));
    }

    #[test]
    fn progressive_enforcement_and_manual_actions_are_audited() {
        use sunrise_plugin_sdk::player::MockPlayer;
        use sunrise_plugin_sdk::spatial::Location;

        let mut host = LiveServerHost::new();
        let world = ok(WorldId::new("overworld"));
        let steve = player(1);
        let alex = player(2);
        host.server_mut().add_player(MockPlayer::new(
            steve,
            "Steve",
            Location::at(world.clone(), 0.0, 64.0, 0.0),
        ));
        host.server_mut().add_player(MockPlayer::new(
            alex,
            "Alex",
            Location::at(world, 0.0, 64.0, 0.0),
        ));
        let service = AnticheatService::new();
        let config = AnticheatConfig {
            warn_at: 1,
            kick_at: 100,
            ban_at: 200,
            ..AnticheatConfig::default()
        };
        ok(service.set_config(config));
        let observation = MovementObservation {
            horizontal_distance: 50.0,
            delta_ms: 1_000,
            airborne_ticks: 0,
            fall_distance: 0.0,
            client_on_ground: true,
            packets: 1,
            window_ms: 0,
            timer_packets: 0,
            timer_window_ms: 0,
            exempt: false,
        };
        let outcome =
            ok(service.observe_movement_enforced(&mut host, steve, "Steve", &observation, 1_000));
        assert_eq!(outcome.action, Some(ProgressiveAction::Warn));
        let steve_view = ok(host.server().mock_player(steve).ok_or("missing"));
        assert!(
            steve_view
                .sent_components()
                .iter()
                .any(|c| c.to_plain_text().contains("Warning"))
        );
        assert_eq!(service.audit_log().len(), 1);
        assert!(!service.audit_log()[0].manual);

        service.apply_manual_action(
            &mut host,
            alex,
            "Alex",
            ProgressiveAction::Kick,
            Some("test kick".to_owned()),
            2_000,
        );
        let alex_view = ok(host.server().mock_player(alex).ok_or("missing"));
        assert!(alex_view.kick_reason().is_some());
        service.apply_manual_action(
            &mut host,
            alex,
            "Alex",
            ProgressiveAction::Ban,
            Some("test ban".to_owned()),
            3_000,
        );
        assert!(host.ban_list().get_ban("Alex").is_some());
        let audit = service.audit_log();
        assert_eq!(audit.len(), 3);
        assert!(audit[1].manual && audit[2].manual);
        assert_eq!(audit[2].action, ProgressiveAction::Ban);
    }

    #[test]
    fn config_round_trip_and_validation() {
        use sunrise_plugin_sdk::config::MemoryConfigStore;

        let store = MemoryConfigStore::new();
        let config = AnticheatConfig {
            max_reach: 4.5,
            warn_at: 2,
            kick_at: 4,
            ban_at: 8,
            ..AnticheatConfig::default()
        };
        ok(save_config(&store, &config));
        assert_eq!(ok(load_config(&store)), config);
        ok(store.save_raw(CONFIG_PATH, "warn_at = 10\nkick_at = 5\nban_at = 20"));
        assert!(load_config(&store).is_err());
        let invalid = AnticheatConfig {
            ban_at: 3,
            ..AnticheatConfig::default()
        };
        assert!(save_config(&store, &invalid).is_err());
    }

    #[test]
    fn snapshot_json_and_lifecycle() {
        let service = AnticheatService::new();
        ok(service.record_violations(player(42), "SecretPlayerName", &[CheckKind::Killaura], 0));
        let snapshot = service.panel_snapshot();
        assert_eq!(snapshot.plugin, PLUGIN_NAME);
        assert_eq!(snapshot.monitored_players, 1);
        assert_eq!(snapshot.total_violations, 1);
        assert_eq!(snapshot.combat_violations, 1);
        assert_eq!(snapshot.movement_violations, 0);
        let json = service.panel_snapshot_json();
        let value: serde_json::Value = ok(serde_json::from_str(&json));
        assert_eq!(value["plugin"], PLUGIN_NAME);
        assert_eq!(value["total_violations"], 1);
        assert!(!json.contains("SecretPlayerName"));
        assert!(!json.contains("killaura"));
        let descriptor = format!("{:?}", service.panel_descriptor());
        assert!(!descriptor.contains("SecretPlayerName"));

        let dir = temp_dir("lifecycle");
        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        let mut manager = PluginManager::new();
        assert!(
            manager
                .register(Box::new(SunriseAnticheatPlugin::new()))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }
}
