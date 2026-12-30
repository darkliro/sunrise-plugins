#![forbid(unsafe_code)]
//! `sunrise-anticheat`: deterministic movement/combat checks, violation decay and progressive actions.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::error::SdkResult;
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext, ServerContext};

pub const PLUGIN_NAME: &str = "sunrise-anticheat";
pub const AC_PREFIX: &str = "[Anticheat]";
pub const ADMIN_PERMISSION: &str = "sunrise.anticheat.admin";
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

struct AnticheatState {
    config: AnticheatConfig,
    players: BTreeMap<PlayerId, PlayerState>,
    check_counts: [u64; 8],
    pending_alerts: Vec<AlertRecord>,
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
        })
    }

    fn lock(&self) -> MutexGuard<'_, AnticheatState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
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
        state.alerts_enabled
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
        decay as u32
    }

    #[must_use]
    pub fn reset_player(&self, player: PlayerId) -> bool {
        let mut state = self.lock();
        let removed = state.players.remove(&player).is_some();
        if removed {
            state.revision = state.revision.saturating_add(1);
        }
        removed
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
        let usage = format!("{AC_PREFIX} Usage: /ac <status|vl|reset|alerts|alerts-list|export>");
        sink.send_message(&usage);
        return CommandResult::Usage(usage);
    };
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

impl Plugin for SunriseAnticheatPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("ac")
                .alias("anticheat")
                .permission(ADMIN_PERMISSION)
                .description("Inspect and manage anticheat violations")
                .usage("/ac <status|vl|reset|alerts|alerts-list|takealerts|export>")
                .subcommand(CommandSpec::new("status"))
                .subcommand(CommandSpec::new("vl").arg(ArgSpec::required("player")))
                .subcommand(CommandSpec::new("reset").arg(ArgSpec::required("player")))
                .subcommand(CommandSpec::new("alerts").arg(ArgSpec::optional("toggle")))
                .subcommand(CommandSpec::new("alerts-list"))
                .subcommand(CommandSpec::new("takealerts"))
                .subcommand(CommandSpec::new("export")),
            Box::new(move |command_ctx, server, sink| {
                handle_ac_command(&service, command_ctx, server, sink)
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

        let mut host = LiveServerHost::new();
        let mut manager = PluginManager::new();
        assert!(
            manager
                .register(Box::new(SunriseAnticheatPlugin::new()))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
    }
}
