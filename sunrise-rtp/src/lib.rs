#![forbid(unsafe_code)]
//! `sunrise-rtp`: safe random teleport with radius, world border, biome filter, cooldown and cost.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::config::{ConfigStore, ScopedConfigStore};
use sunrise_plugin_sdk::environment::Environment;
use sunrise_plugin_sdk::error::SdkResult;
use sunrise_plugin_sdk::event::EventPriority;
use sunrise_plugin_sdk::events::player::{PlayerMoveEvent, PlayerQuitEvent};
use sunrise_plugin_sdk::feedback::{Particle, Sound, SoundCategory};
use sunrise_plugin_sdk::identity::{PlayerId, WorldId};
use sunrise_plugin_sdk::pdc::NamespacedKey;
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext, ServerContext};
use sunrise_plugin_sdk::spatial::{BlockPos, Location};
use sunrise_plugin_sdk::world::World;
use sunrise_plugin_sdk::world_services::EconomyProvider;

mod storage;
use crate::storage::{atomic_write, confined_read_path, confined_write_path};

pub const PLUGIN_NAME: &str = "sunrise-rtp";
pub const ADMIN_PERMISSION: &str = "sunrise.rtp.admin";
pub const CONFIG_PATH: &str = "rtp.toml";
pub const STATE_FILE: &str = "rtp-state.json";
const STATE_VERSION: u32 = 1;
pub const RTP_PREFIX: &str = "[RTP]";
pub const DEFAULT_MIN_RADIUS: u32 = 100;
pub const DEFAULT_MAX_RADIUS: u32 = 5_000;
pub const DEFAULT_BORDER_RADIUS: u32 = 10_000;
pub const DEFAULT_COOLDOWN_MS: u64 = 60_000;
pub const DEFAULT_COST: u64 = 100;
pub const DEFAULT_MAX_ATTEMPTS: u32 = 16;
pub const DEFAULT_WARMUP_MS: u64 = 3_000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RtpConfig {
    pub min_radius: u32,
    pub max_radius: u32,
    pub border_radius: u32,
    pub cooldown_ms: u64,
    pub cost: u64,
    pub max_attempts: u32,
    pub allowed_worlds: Vec<String>,
    pub blocked_biomes: Vec<String>,
    pub warmup_ms: u64,
    pub bypass_permission: String,
    pub world_profiles: BTreeMap<String, WorldRtpSettings>,
    pub blocked_blocks: Vec<String>,
    pub protected_zones: Vec<ProtectedZone>,
    pub cooldown_groups: BTreeMap<String, u64>,
    pub teleport_sound: String,
    pub teleport_particle: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorldRtpSettings {
    pub min_radius: Option<u32>,
    pub max_radius: Option<u32>,
    pub center_x: i32,
    pub center_z: i32,
    pub cooldown_group: String,
}

impl Default for WorldRtpSettings {
    fn default() -> Self {
        Self {
            min_radius: None,
            max_radius: None,
            center_x: 0,
            center_z: 0,
            cooldown_group: "default".to_owned(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtectedZone {
    pub world: String,
    pub min_x: i32,
    pub max_x: i32,
    pub min_z: i32,
    pub max_z: i32,
}

impl ProtectedZone {
    #[must_use]
    pub fn contains(&self, x: i32, z: i32) -> bool {
        x >= self.min_x.min(self.max_x)
            && x <= self.min_x.max(self.max_x)
            && z >= self.min_z.min(self.max_z)
            && z <= self.min_z.max(self.max_z)
    }
}

/// Soft protection hook implemented by WorldGuard / Claims adapters.
pub trait ProtectionProvider: Send + Sync {
    fn is_protected(&self, world: &str, x: i32, z: i32) -> bool;
}

impl Default for RtpConfig {
    fn default() -> Self {
        Self {
            min_radius: DEFAULT_MIN_RADIUS,
            max_radius: DEFAULT_MAX_RADIUS,
            border_radius: DEFAULT_BORDER_RADIUS,
            cooldown_ms: DEFAULT_COOLDOWN_MS,
            cost: DEFAULT_COST,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            allowed_worlds: vec!["world".to_owned()],
            blocked_biomes: Vec::new(),
            warmup_ms: DEFAULT_WARMUP_MS,
            bypass_permission: "sunrise.rtp.bypass".to_owned(),
            world_profiles: BTreeMap::new(),
            blocked_blocks: Vec::new(),
            protected_zones: Vec::new(),
            cooldown_groups: BTreeMap::new(),
            teleport_sound: "entity.enderman.teleport".to_owned(),
            teleport_particle: "portal".to_owned(),
        }
    }
}

impl RtpConfig {
    pub fn validate(&self) -> Result<(), RtpError> {
        if self.min_radius == 0 {
            return Err(RtpError::InvalidRadius);
        }
        if self.max_radius < self.min_radius {
            return Err(RtpError::InvalidRadius);
        }
        if self.border_radius < self.max_radius {
            return Err(RtpError::InvalidBorder);
        }
        if self.max_attempts == 0 {
            return Err(RtpError::InvalidAttempts);
        }
        if self.allowed_worlds.is_empty()
            || self
                .allowed_worlds
                .iter()
                .any(|world| world.trim().is_empty() || world.len() > 64)
        {
            return Err(RtpError::InvalidWorlds);
        }
        if self
            .blocked_biomes
            .iter()
            .any(|biome| biome.trim().is_empty() || biome.len() > 64)
        {
            return Err(RtpError::InvalidBiomes);
        }
        if self.warmup_ms > 60_000 {
            return Err(RtpError::InvalidWarmup);
        }
        if self.bypass_permission.trim().is_empty()
            || self.bypass_permission.len() > 128
            || self.bypass_permission.chars().any(char::is_control)
        {
            return Err(RtpError::InvalidPermission);
        }
        if self.blocked_blocks.iter().any(|block| {
            block.trim().is_empty() || block.len() > 64 || block.chars().any(char::is_control)
        }) {
            return Err(RtpError::InvalidBlocks);
        }
        if self
            .protected_zones
            .iter()
            .any(|zone| zone.world.trim().is_empty() || zone.world.len() > 64)
        {
            return Err(RtpError::InvalidZone);
        }
        for (world, profile) in &self.world_profiles {
            if world.trim().is_empty() || world.len() > 64 {
                return Err(RtpError::InvalidWorlds);
            }
            let min = profile.min_radius.unwrap_or(self.min_radius);
            let max = profile.max_radius.unwrap_or(self.max_radius);
            if min == 0 || max < min {
                return Err(RtpError::InvalidRadius);
            }
            if profile.cooldown_group.trim().is_empty() || profile.cooldown_group.len() > 64 {
                return Err(RtpError::InvalidCooldown);
            }
        }
        for (group, cooldown) in &self.cooldown_groups {
            if group.trim().is_empty() || group.len() > 64 || *cooldown == 0 {
                return Err(RtpError::InvalidCooldown);
            }
        }
        for key in [&self.teleport_sound, &self.teleport_particle] {
            if key.trim().is_empty() || NamespacedKey::parse(key).is_err() {
                return Err(RtpError::InvalidEffects);
            }
        }
        Ok(())
    }

    #[must_use]
    pub fn world_settings(&self, world: &str) -> WorldRtpSettings {
        let mut settings = self.world_profiles.get(world).cloned().unwrap_or_default();
        settings.min_radius = Some(settings.min_radius.unwrap_or(self.min_radius));
        settings.max_radius = Some(settings.max_radius.unwrap_or(self.max_radius));
        settings
    }

    #[must_use]
    pub fn cooldown_for_group(&self, group: &str) -> u64 {
        self.cooldown_groups
            .get(group)
            .copied()
            .unwrap_or(self.cooldown_ms)
    }

    #[must_use]
    pub fn in_protected_zone(&self, world: &str, x: i32, z: i32) -> bool {
        self.protected_zones
            .iter()
            .any(|zone| zone.world.eq_ignore_ascii_case(world) && zone.contains(x, z))
    }

    #[must_use]
    pub fn block_blocked(&self, block_key: &str) -> bool {
        let short = block_key.rsplit_once(':').map_or(block_key, |(_, key)| key);
        self.blocked_blocks.iter().any(|blocked| {
            let blocked_short = blocked
                .rsplit_once(':')
                .map_or(blocked.as_str(), |(_, key)| key);
            blocked.eq_ignore_ascii_case(block_key) || blocked_short.eq_ignore_ascii_case(short)
        })
    }

    #[must_use]
    pub fn world_allowed(&self, world: &str) -> bool {
        self.allowed_worlds
            .iter()
            .any(|allowed| allowed == "*" || allowed.eq_ignore_ascii_case(world))
    }

    #[must_use]
    pub fn biome_blocked(&self, biome: &str) -> bool {
        let short = biome.rsplit_once(':').map_or(biome, |(_, key)| key);
        self.blocked_biomes.iter().any(|blocked| {
            let blocked_short = blocked
                .rsplit_once(':')
                .map_or(blocked.as_str(), |(_, key)| key);
            blocked.eq_ignore_ascii_case(biome) || blocked_short.eq_ignore_ascii_case(short)
        })
    }
}

pub fn load_config(store: &dyn ConfigStore) -> SdkResult<RtpConfig> {
    match store.load_raw(CONFIG_PATH)? {
        Some(raw) => toml::from_str::<RtpConfig>(&raw).map_err(|err| {
            sunrise_plugin_sdk::error::SdkError::ConfigError(format!(
                "invalid {CONFIG_PATH}: {err}"
            ))
        }),
        None => Ok(RtpConfig::default()),
    }
}

pub fn save_config(store: &dyn ConfigStore, config: &RtpConfig) -> SdkResult<()> {
    let raw = toml::to_string(config).map_err(|err| {
        sunrise_plugin_sdk::error::SdkError::ConfigError(format!(
            "failed to render {CONFIG_PATH}: {err}"
        ))
    })?;
    store.save_raw(CONFIG_PATH, &raw)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RtpError {
    InvalidRadius,
    InvalidBorder,
    InvalidAttempts,
    InvalidWorlds,
    InvalidBiomes,
    InvalidWarmup,
    InvalidPermission,
    InvalidBlocks,
    InvalidZone,
    InvalidCooldown,
    InvalidEffects,
    WorldNotAllowed,
    OnCooldown,
    InsufficientFunds,
    NoSafeLocation,
    WorldNotFound,
    TeleportFailed,
}

impl fmt::Display for RtpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRadius => {
                f.write_str("min radius must be positive and at most max radius")
            }
            Self::InvalidBorder => f.write_str("world border must be at least max radius"),
            Self::InvalidAttempts => f.write_str("max attempts must be greater than zero"),
            Self::InvalidWorlds => f.write_str("at least one valid allowed world is required"),
            Self::InvalidBiomes => f.write_str("blocked biome names must be non-empty and short"),
            Self::InvalidWarmup => f.write_str("warmup must be at most 60000ms"),
            Self::InvalidPermission => f.write_str("bypass permission must be 1-128 characters"),
            Self::InvalidBlocks => f.write_str("blocked block names must be non-empty and short"),
            Self::InvalidZone => f.write_str("protected zones need a valid world name"),
            Self::InvalidCooldown => f.write_str("cooldown groups need a name and positive ms"),
            Self::InvalidEffects => f.write_str("teleport particle and sound must be valid keys"),
            Self::WorldNotAllowed => f.write_str("random teleport is not allowed in that world"),
            Self::OnCooldown => f.write_str("random teleport is still on cooldown"),
            Self::InsufficientFunds => f.write_str("not enough funds for random teleport"),
            Self::NoSafeLocation => f.write_str("no safe location found within the radius"),
            Self::WorldNotFound => f.write_str("target world is not loaded"),
            Self::TeleportFailed => f.write_str("teleport could not be applied"),
        }
    }
}

impl std::error::Error for RtpError {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RtpResult {
    pub player: PlayerId,
    pub world: String,
    pub x: i32,
    pub y: i32,
    pub z: i32,
    pub biome: String,
    pub cost: u64,
    pub attempts: u32,
}

struct RtpState {
    config: RtpConfig,
    seed: u64,
    last_use: BTreeMap<PlayerId, u64>,
    group_last_use: BTreeMap<PlayerId, BTreeMap<String, u64>>,
    balances: BTreeMap<PlayerId, u64>,
    warmups: BTreeMap<PlayerId, u64>,
    total_teleports: u64,
    total_spent: u64,
    cooldown_rejections: u64,
    no_safe_location: u64,
    vault_paid: u64,
    vault_failures: u64,
    revision: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    seed: u64,
    #[serde(default)]
    last_use: BTreeMap<PlayerId, u64>,
    #[serde(default)]
    group_last_use: BTreeMap<PlayerId, BTreeMap<String, u64>>,
    #[serde(default)]
    balances: BTreeMap<PlayerId, u64>,
    #[serde(default)]
    total_teleports: u64,
    #[serde(default)]
    total_spent: u64,
    #[serde(default)]
    cooldown_rejections: u64,
    #[serde(default)]
    no_safe_location: u64,
    #[serde(default)]
    vault_paid: u64,
    #[serde(default)]
    vault_failures: u64,
}

pub struct RtpService {
    state: Mutex<RtpState>,
    protection: Mutex<Option<Arc<dyn ProtectionProvider>>>,
    data_dir: Mutex<Option<PathBuf>>,
    write_lock: Arc<Mutex<()>>,
    last_written_revision: Arc<Mutex<u64>>,
}

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

impl RtpService {
    #[must_use]
    pub fn new() -> Self {
        Self::with_seed(RtpConfig::default(), 0x5eed_1234_abcd_ef01)
    }

    #[must_use]
    pub fn with_seed(config: RtpConfig, seed: u64) -> Self {
        Self {
            state: Mutex::new(RtpState {
                config,
                seed,
                last_use: BTreeMap::new(),
                group_last_use: BTreeMap::new(),
                balances: BTreeMap::new(),
                warmups: BTreeMap::new(),
                total_teleports: 0,
                total_spent: 0,
                cooldown_rejections: 0,
                no_safe_location: 0,
                vault_paid: 0,
                vault_failures: 0,
                revision: 0,
            }),
            protection: Mutex::new(None),
            data_dir: Mutex::new(None),
            write_lock: Arc::new(Mutex::new(())),
            last_written_revision: Arc::new(Mutex::new(0)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, RtpState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set_data_dir(&self, dir: PathBuf) {
        *self.data_dir.lock().unwrap_or_else(PoisonError::into_inner) = Some(dir);
    }

    pub fn set_protection_provider(&self, provider: Arc<dyn ProtectionProvider>) {
        *self
            .protection
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(provider);
    }

    pub fn clear_protection_provider(&self) {
        *self
            .protection
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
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
            seed: state.seed,
            last_use: state.last_use.clone(),
            group_last_use: state.group_last_use.clone(),
            balances: state.balances.clone(),
            total_teleports: state.total_teleports,
            total_spent: state.total_spent,
            cooldown_rejections: state.cooldown_rejections,
            no_safe_location: state.no_safe_location,
            vault_paid: state.vault_paid,
            vault_failures: state.vault_failures,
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
        state.seed = stored.seed;
        state.last_use = stored.last_use;
        state.group_last_use = stored.group_last_use;
        state.balances = stored.balances;
        state.total_teleports = stored.total_teleports;
        state.total_spent = stored.total_spent;
        state.cooldown_rejections = stored.cooldown_rejections;
        state.no_safe_location = stored.no_safe_location;
        state.vault_paid = stored.vault_paid;
        state.vault_failures = stored.vault_failures;
        state.warmups.clear();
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

    pub fn reload_config(&self, store: &dyn ConfigStore) -> SdkResult<RtpConfig> {
        let config = load_config(store)?;
        config
            .validate()
            .map_err(|err| sunrise_plugin_sdk::error::SdkError::ConfigError(err.to_string()))?;
        self.set_config(config.clone())
            .map_err(|err| sunrise_plugin_sdk::error::SdkError::ConfigError(err.to_string()))?;
        Ok(config)
    }

    pub fn persist_config(&self, store: &dyn ConfigStore) -> SdkResult<()> {
        save_config(store, &self.config())
    }

    pub fn warmup_started_at(&self, player: PlayerId) -> Option<u64> {
        self.lock().warmups.get(&player).copied()
    }

    pub fn begin_warmup(&self, player: PlayerId, now_ms: u64) {
        let mut state = self.lock();
        state.warmups.insert(player, now_ms);
        state.revision = state.revision.saturating_add(1);
    }

    pub fn clear_warmup(&self, player: PlayerId) -> bool {
        let mut state = self.lock();
        let removed = state.warmups.remove(&player).is_some();
        if removed {
            state.revision = state.revision.saturating_add(1);
        }
        removed
    }

    pub fn record_vault_outcome(&self, success: bool, amount: u64) {
        let mut state = self.lock();
        if success {
            state.vault_paid = state.vault_paid.saturating_add(amount);
        } else {
            state.vault_failures = state.vault_failures.saturating_add(1);
        }
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
    }

    pub fn set_config(&self, config: RtpConfig) -> Result<(), RtpError> {
        config.validate()?;
        let mut state = self.lock();
        state.config = config;
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(())
    }

    #[must_use]
    pub fn config(&self) -> RtpConfig {
        self.lock().config.clone()
    }

    pub fn credit(&self, player: PlayerId, amount: u64) {
        let mut state = self.lock();
        let balance = state.balances.entry(player).or_insert(0);
        *balance = balance.saturating_add(amount);
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
    }

    #[must_use]
    pub fn balance(&self, player: PlayerId) -> u64 {
        self.lock().balances.get(&player).copied().unwrap_or(0)
    }

    #[must_use]
    pub fn cooldown_remaining_ms(&self, player: PlayerId, now_ms: u64) -> u64 {
        let state = self.lock();
        match state.last_use.get(&player) {
            Some(last) => last
                .saturating_add(state.config.cooldown_ms)
                .saturating_sub(now_ms),
            None => 0,
        }
    }

    #[must_use]
    pub fn cooldown_remaining_ms_for(&self, player: PlayerId, world: &str, now_ms: u64) -> u64 {
        let state = self.lock();
        let settings = state.config.world_settings(world);
        let cooldown = state.config.cooldown_for_group(&settings.cooldown_group);
        let Some(last) = state
            .group_last_use
            .get(&player)
            .and_then(|groups| groups.get(&settings.cooldown_group))
        else {
            return 0;
        };
        last.saturating_add(cooldown).saturating_sub(now_ms)
    }

    fn check_world_and_cooldown(
        state: &mut RtpState,
        config: &RtpConfig,
        player: PlayerId,
        world: &str,
        now_ms: u64,
    ) -> Result<(), RtpError> {
        if !config.world_allowed(world) {
            return Err(RtpError::WorldNotAllowed);
        }
        let settings = config.world_settings(world);
        let cooldown = config.cooldown_for_group(&settings.cooldown_group);
        let on_cooldown = state
            .group_last_use
            .get(&player)
            .and_then(|groups| groups.get(&settings.cooldown_group))
            .is_some_and(|last| now_ms < last.saturating_add(cooldown));
        if on_cooldown {
            state.cooldown_rejections = state.cooldown_rejections.saturating_add(1);
            state.revision = state.revision.saturating_add(1);
            return Err(RtpError::OnCooldown);
        }
        Ok(())
    }

    fn sample_locked<F>(
        state: &mut RtpState,
        config: &RtpConfig,
        world: &str,
        provider: Option<&Arc<dyn ProtectionProvider>>,
        mut sample: F,
    ) -> Result<(i32, i32, i32, String, u32), RtpError>
    where
        F: FnMut(i32, i32) -> Option<(i32, String)>,
    {
        let settings = config.world_settings(world);
        let min_radius = settings.min_radius.unwrap_or(config.min_radius);
        let max_radius = settings
            .max_radius
            .unwrap_or(config.max_radius)
            .max(min_radius);
        let span = u64::from(max_radius - min_radius + 1);
        for attempt in 1..=config.max_attempts {
            let radius = min_radius + (splitmix64(&mut state.seed) % span) as u32;
            let angle =
                (splitmix64(&mut state.seed) % 65_536) as f64 / 65_536.0 * std::f64::consts::TAU;
            let x = settings
                .center_x
                .saturating_add((angle.cos() * f64::from(radius)).round() as i32);
            let z = settings
                .center_z
                .saturating_add((angle.sin() * f64::from(radius)).round() as i32);
            if config.in_protected_zone(world, x, z) {
                continue;
            }
            if provider.is_some_and(|provider| provider.is_protected(world, x, z)) {
                continue;
            }
            let Some((y, biome)) = sample(x, z) else {
                continue;
            };
            if config.biome_blocked(&biome) {
                continue;
            }
            return Ok((x, y, z, biome, attempt));
        }
        state.no_safe_location = state.no_safe_location.saturating_add(1);
        state.revision = state.revision.saturating_add(1);
        Err(RtpError::NoSafeLocation)
    }

    /// Teleports after sampling a safe candidate; `sample` returns `Some((y, biome))` for a safe
    /// candidate or `None` when the candidate is unsafe and should be retried.
    pub fn teleport_safe<F>(
        &self,
        player: PlayerId,
        world: &str,
        now_ms: u64,
        mut sample: F,
    ) -> Result<RtpResult, RtpError>
    where
        F: FnMut(i32, i32) -> Option<(i32, String)>,
    {
        let mut state = self.lock();
        let config = state.config.clone();
        Self::check_world_and_cooldown(&mut state, &config, player, world, now_ms)?;
        if state.balances.get(&player).copied().unwrap_or(0) < config.cost {
            return Err(RtpError::InsufficientFunds);
        }
        let provider = self
            .protection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let (x, y, z, biome, attempts) =
            Self::sample_locked(&mut state, &config, world, provider.as_ref(), &mut sample)?;
        let balance = state.balances.entry(player).or_insert(0);
        *balance = balance.saturating_sub(config.cost);
        state.last_use.insert(player, now_ms);
        let group = config.world_settings(world).cooldown_group;
        state
            .group_last_use
            .entry(player)
            .or_default()
            .insert(group, now_ms);
        state.warmups.remove(&player);
        state.total_teleports = state.total_teleports.saturating_add(1);
        state.total_spent = state.total_spent.saturating_add(config.cost);
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(RtpResult {
            player,
            world: world.to_owned(),
            x,
            y,
            z,
            biome,
            cost: config.cost,
            attempts,
        })
    }

    /// Teleports after charging through an external economy callback (Vault bridge).
    pub fn teleport_safe_paid<F, P>(
        &self,
        player: PlayerId,
        world: &str,
        now_ms: u64,
        mut sample: F,
        mut pay: P,
    ) -> Result<RtpResult, RtpError>
    where
        F: FnMut(i32, i32) -> Option<(i32, String)>,
        P: FnMut(u64) -> bool,
    {
        let mut state = self.lock();
        let config = state.config.clone();
        Self::check_world_and_cooldown(&mut state, &config, player, world, now_ms)?;
        let provider = self
            .protection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let (x, y, z, biome, attempts) =
            Self::sample_locked(&mut state, &config, world, provider.as_ref(), &mut sample)?;
        if config.cost > 0 && !pay(config.cost) {
            return Err(RtpError::InsufficientFunds);
        }
        state.last_use.insert(player, now_ms);
        let group = config.world_settings(world).cooldown_group;
        state
            .group_last_use
            .entry(player)
            .or_default()
            .insert(group, now_ms);
        state.warmups.remove(&player);
        state.total_teleports = state.total_teleports.saturating_add(1);
        state.total_spent = state.total_spent.saturating_add(config.cost);
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(RtpResult {
            player,
            world: world.to_owned(),
            x,
            y,
            z,
            biome,
            cost: config.cost,
            attempts,
        })
    }

    pub fn teleport<F>(
        &self,
        player: PlayerId,
        world: &str,
        now_ms: u64,
        mut biome_at: F,
    ) -> Result<RtpResult, RtpError>
    where
        F: FnMut(i32, i32) -> Option<String>,
    {
        self.teleport_safe(player, world, now_ms, |x, z| {
            biome_at(x, z).map(|biome| (64, biome))
        })
    }

    pub fn teleport_simple(
        &self,
        player: PlayerId,
        world: &str,
        biome: &str,
        now_ms: u64,
    ) -> Result<RtpResult, RtpError> {
        self.teleport_safe(player, world, now_ms, |_, _| Some((64, biome.to_owned())))
    }

    pub fn safe_y_at(world: &dyn World, x: i32, z: i32) -> Option<(i32, String)> {
        Self::safe_y_at_with_blocks(world, x, z, &[])
    }

    pub fn safe_y_at_with_blocks(
        world: &dyn World,
        x: i32,
        z: i32,
        blocked_blocks: &[String],
    ) -> Option<(i32, String)> {
        let blocked = |material: &str| -> bool {
            let short = material.rsplit_once(':').map_or(material, |(_, key)| key);
            blocked_blocks.iter().any(|entry| {
                let entry_short = entry
                    .rsplit_once(':')
                    .map_or(entry.as_str(), |(_, key)| key);
                entry.eq_ignore_ascii_case(material) || entry_short.eq_ignore_ascii_case(short)
            })
        };
        let unsafe_floor = |key: &str| -> bool {
            key == "air"
                || key.contains("water")
                || key.contains("lava")
                || key.contains("fire")
                || key.contains("powder_snow")
                || key.contains("leaves")
                || key.contains("bedrock")
                || key.contains("magma")
                || key.contains("cactus")
        };
        let passable = |key: &str| -> bool {
            key == "air" || key == "cave_air" || key == "void_air" || key == "short_grass"
        };
        let environment = world.environment();
        let candidates: Box<dyn Iterator<Item = i32>> = match environment {
            Environment::Normal => Box::new(std::iter::once(world.highest_block_y(x, z))),
            Environment::Nether => Box::new((5..=120).rev()),
            Environment::TheEnd => Box::new((1..=120).rev()),
            _ => Box::new(std::iter::once(world.highest_block_y(x, z))),
        };
        for floor_y in candidates {
            let floor = world.get_block(BlockPos::new(x, floor_y, z));
            let floor_key = floor.material.key().key().to_owned();
            if unsafe_floor(&floor_key) || blocked(&floor_key) {
                continue;
            }
            let feet = world.get_block(BlockPos::new(x, floor_y + 1, z));
            let head = world.get_block(BlockPos::new(x, floor_y + 2, z));
            let feet_key = feet.material.key().key().to_owned();
            let head_key = head.material.key().key().to_owned();
            if !passable(&feet_key) || !passable(&head_key) {
                continue;
            }
            let biome = world.biome(BlockPos::new(x, floor_y + 1, z)).to_string();
            return Some((floor_y + 1, biome));
        }
        None
    }

    #[must_use]
    pub fn panel_snapshot(&self) -> RtpPanelSnapshot {
        let state = self.lock();
        RtpPanelSnapshot {
            plugin: PLUGIN_NAME.to_owned(),
            min_radius: state.config.min_radius,
            max_radius: state.config.max_radius,
            border_radius: state.config.border_radius,
            cooldown_ms: state.config.cooldown_ms,
            cost: state.config.cost,
            max_attempts: state.config.max_attempts,
            allowed_worlds: state.config.allowed_worlds.len(),
            blocked_biomes: state.config.blocked_biomes.len(),
            total_teleports: state.total_teleports,
            total_spent: state.total_spent,
            cooldown_rejections: state.cooldown_rejections,
            no_safe_location: state.no_safe_location,
            vault_paid: state.vault_paid,
            vault_failures: state.vault_failures,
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
        let worlds = self.config().allowed_worlds;
        let lines = vec![
            format!("radius: {}-{}", snapshot.min_radius, snapshot.max_radius),
            format!("border: {}", snapshot.border_radius),
            format!("worlds: {}", worlds.join(", ")),
        ];
        PanelDescriptor::new(PLUGIN_NAME, Component::text("Sunrise RTP"))
            .with_revision(snapshot.revision)
            .with_widgets(vec![
                PanelWidget::metric("total_teleports", snapshot.total_teleports as f64),
                PanelWidget::metric("total_spent", snapshot.total_spent as f64),
                PanelWidget::metric("cooldown_rejections", snapshot.cooldown_rejections as f64),
                PanelWidget::metric("no_safe_location", snapshot.no_safe_location as f64),
                PanelWidget::log(lines),
            ])
    }
}

impl Default for RtpService {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RtpPanelSnapshot {
    pub plugin: String,
    pub min_radius: u32,
    pub max_radius: u32,
    pub border_radius: u32,
    pub cooldown_ms: u64,
    pub cost: u64,
    pub max_attempts: u32,
    pub allowed_worlds: usize,
    pub blocked_biomes: usize,
    pub total_teleports: u64,
    pub total_spent: u64,
    pub cooldown_rejections: u64,
    pub no_safe_location: u64,
    pub vault_paid: u64,
    pub vault_failures: u64,
    pub revision: u64,
}

pub fn plugin_meta() -> PluginMeta {
    PluginMeta::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION")).with_api_version(ApiVersion::new(8, 0))
}

pub struct SunriseRtpPlugin {
    meta: PluginMeta,
    service: Arc<RtpService>,
}

impl SunriseRtpPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self::with_service(Arc::new(RtpService::new()))
    }

    #[must_use]
    pub fn with_service(service: Arc<RtpService>) -> Self {
        Self {
            meta: plugin_meta(),
            service,
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<RtpService> {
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

impl Default for SunriseRtpPlugin {
    fn default() -> Self {
        Self::new()
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

fn player_has_permission(server: &mut dyn ServerContext, player: PlayerId, node: &str) -> bool {
    let mut granted = false;
    server.with_player(player, &mut |target| {
        granted = target.has_permission(node) || target.is_op();
    });
    granted
}

fn player_world_name(server: &mut dyn ServerContext, player: PlayerId) -> Option<String> {
    let mut world = None;
    server.with_player(player, &mut |target| {
        world = Some(target.location().world.as_str().to_owned());
    });
    world
}

fn handle_rtp_command(
    service: &RtpService,
    ctx: &CommandContext<'_>,
    server: &mut dyn ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(player) = ctx.actor.player_id() else {
        let message = format!("{RTP_PREFIX} Player-only command.");
        sink.send_message(&message);
        return CommandResult::Error(message);
    };
    let config = service.config();
    let world = ctx
        .args
        .first()
        .cloned()
        .or_else(|| player_world_name(server, player))
        .unwrap_or_else(|| "world".to_owned());
    let now = now_ms();
    if !config.world_allowed(&world) {
        let message = format!("{RTP_PREFIX} {}", RtpError::WorldNotAllowed);
        sink.send_message(&message);
        return CommandResult::Error(message);
    }
    let bypass = player_has_permission(server, player, &config.bypass_permission);
    if config.warmup_ms > 0 && !bypass {
        match service.warmup_started_at(player) {
            None => {
                service.begin_warmup(player, now);
                let seconds = config.warmup_ms.div_ceil(1_000).max(1);
                let message = format!(
                    "{RTP_PREFIX} Warmup started: stay still and run /rtp again in {}s to teleport.",
                    seconds
                );
                sink.send_message(&message);
                return CommandResult::Ok(Some(message));
            }
            Some(started) => {
                let elapsed = now.saturating_sub(started);
                if elapsed < config.warmup_ms {
                    let remaining = config
                        .warmup_ms
                        .saturating_sub(elapsed)
                        .div_ceil(1_000)
                        .max(1);
                    let message =
                        format!("{RTP_PREFIX} Warmup in progress: {}s remaining.", remaining);
                    sink.send_message(&message);
                    return CommandResult::Error(message);
                }
                service.clear_warmup(player);
            }
        }
    }
    let Some(world_id) = WorldId::new(world.clone()).ok() else {
        let message = format!("{RTP_PREFIX} {}", RtpError::WorldNotFound);
        sink.send_message(&message);
        return CommandResult::Error(message);
    };
    let provider = server.services().get::<Arc<dyn EconomyProvider>>();
    if let Some(protection) = server.services().get::<Arc<dyn ProtectionProvider>>() {
        service.set_protection_provider((*protection).clone());
    }
    let cost = config.cost;
    let blocked_blocks = config.blocked_blocks.clone();
    let mut outcome: Option<Result<RtpResult, RtpError>> = None;
    let found = server.with_world(&world_id, &mut |world_view| {
        let border = *world_view.world_border();
        let sampler = |x: i32, z: i32| -> Option<(i32, String)> {
            if !border.is_inside(f64::from(x), f64::from(z)) {
                return None;
            }
            RtpService::safe_y_at_with_blocks(world_view, x, z, &blocked_blocks)
        };
        outcome = Some(match provider.as_ref() {
            Some(economy) => service.teleport_safe_paid(player, &world, now, sampler, |amount| {
                if amount == 0 {
                    return true;
                }
                economy.withdraw(player, amount as f64).is_ok()
            }),
            None => {
                if cost > 0 {
                    Err(RtpError::InsufficientFunds)
                } else {
                    service.teleport_safe(player, &world, now, sampler)
                }
            }
        });
    });
    let observed = if found { outcome } else { None };
    let Some(outcome) = observed else {
        let message = format!("{RTP_PREFIX} {}", RtpError::WorldNotFound);
        sink.send_message(&message);
        return CommandResult::Error(message);
    };
    match outcome {
        Ok(result) => {
            let mut teleported = false;
            let dest = Location::at(
                world_id.clone(),
                f64::from(result.x),
                f64::from(result.y),
                f64::from(result.z),
            );
            server.with_player(player, &mut |target| {
                teleported = target.teleport(dest.clone()).is_ok();
            });
            if !teleported {
                if let Some(economy) = &provider
                    && cost > 0
                {
                    let _ = economy.deposit(player, cost as f64);
                }
                let message = format!("{RTP_PREFIX} {}", RtpError::TeleportFailed);
                sink.send_message(&message);
                return CommandResult::Error(message);
            }
            if cost > 0 {
                if provider.is_some() {
                    service.record_vault_outcome(true, cost);
                } else {
                    service.record_vault_outcome(false, 0);
                }
            }
            let destination = Location::at(
                world_id.clone(),
                f64::from(result.x),
                f64::from(result.y),
                f64::from(result.z),
            );
            if let Ok(sound_key) = NamespacedKey::parse(&config.teleport_sound)
                && let Ok(sound) = Sound::new(sound_key, SoundCategory::Players, 0.8, 1.0)
            {
                server.feedback_mut().play_sound(player, &sound);
            }
            if let Ok(particle_key) = NamespacedKey::parse(&config.teleport_particle) {
                let particle = Particle::new(particle_key, 24, 0.4, 0.6, 0.4, 0.05);
                server
                    .feedback_mut()
                    .spawn_particle(&destination, &particle);
            }
            let message = format!(
                "{RTP_PREFIX} Teleported to {} ({}, {}, {}) in {} for {} coins.",
                result.world, result.x, result.y, result.z, result.biome, result.cost
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Err(err) => {
            if matches!(err, RtpError::InsufficientFunds) && cost > 0 {
                service.record_vault_outcome(false, 0);
            }
            let message = format!("{RTP_PREFIX} {err}");
            sink.send_message(&message);
            CommandResult::Error(message)
        }
    }
}

fn handle_rtp_admin_command(
    service: &RtpService,
    ctx: &CommandContext<'_>,
    server: &mut dyn ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    match ctx.args.first().map(String::as_str) {
        Some("reload") => {
            let store = ScopedConfigStore::new(server.config(), PLUGIN_NAME);
            match service.reload_config(&store) {
                Ok(config) => {
                    let message = format!(
                        "{RTP_PREFIX} Config reloaded: radius={}-{} cost={} cooldown={}ms warmup={}ms",
                        config.min_radius,
                        config.max_radius,
                        config.cost,
                        config.cooldown_ms,
                        config.warmup_ms
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{RTP_PREFIX} Reload failed: {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        Some("status") | None => {
            let config = service.config();
            let snapshot = service.panel_snapshot();
            let message = format!(
                "{RTP_PREFIX} radius={}-{} teleports={} spent={} vault_paid={} vault_failures={} zones={} blocks={}",
                snapshot.min_radius,
                snapshot.max_radius,
                snapshot.total_teleports,
                snapshot.total_spent,
                snapshot.vault_paid,
                snapshot.vault_failures,
                config.protected_zones.len(),
                config.blocked_blocks.len()
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some(other) => {
            let message = format!("{RTP_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&message);
            CommandResult::Usage(message)
        }
    }
}

fn register_events(ctx: &mut PluginContext<'_>, service: Arc<RtpService>) {
    let move_service = Arc::clone(&service);
    ctx.subscribe::<PlayerMoveEvent>(EventPriority::Normal, move |event, _server| {
        if event.from.block_pos() != event.to.block_pos() {
            move_service.clear_warmup(event.player);
        }
    });
    let quit_service = Arc::clone(&service);
    ctx.subscribe::<PlayerQuitEvent>(EventPriority::Normal, move |event, _server| {
        quit_service.clear_warmup(event.player);
    });
}

impl Plugin for SunriseRtpPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let config_result = {
            let store = ctx.config();
            if !store.exists(CONFIG_PATH) {
                let config = RtpConfig::default();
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
                RtpConfig::default()
            }
        };
        if let Err(err) = self.service.set_config(config) {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("invalid rtp config: {err}"));
        }
        self.service.set_data_dir(ctx.data_dir());
        if let Err(err) = self.service.load_state() {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to load state: {err}"));
        }
        let command_service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("rtp")
                .description("Teleport to a random safe location")
                .usage("/rtp [world]")
                .arg(ArgSpec::optional("world")),
            Box::new(move |command_ctx, server, sink| {
                handle_rtp_command(&command_service, command_ctx, server, sink)
            }),
        )?;
        let admin_service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("rtpadmin")
                .permission(ADMIN_PERMISSION)
                .description("Reload RTP configuration and inspect status")
                .usage("/rtpadmin <reload|status>")
                .subcommand(CommandSpec::new("reload"))
                .subcommand(CommandSpec::new("status")),
            Box::new(move |command_ctx, server, sink| {
                handle_rtp_admin_command(&admin_service, command_ctx, server, sink)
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

    #[test]
    fn config_validation() {
        let service = RtpService::new();
        let config = RtpConfig {
            min_radius: 0,
            ..RtpConfig::default()
        };
        assert_eq!(service.set_config(config), Err(RtpError::InvalidRadius));
        let config = RtpConfig {
            max_radius: 1_000,
            min_radius: 2_000,
            ..RtpConfig::default()
        };
        assert_eq!(service.set_config(config), Err(RtpError::InvalidRadius));
        let config = RtpConfig {
            border_radius: 100,
            ..RtpConfig::default()
        };
        assert_eq!(service.set_config(config), Err(RtpError::InvalidBorder));
        let config = RtpConfig {
            max_attempts: 0,
            ..RtpConfig::default()
        };
        assert_eq!(service.set_config(config), Err(RtpError::InvalidAttempts));
        let config = RtpConfig {
            allowed_worlds: vec![],
            ..RtpConfig::default()
        };
        assert_eq!(service.set_config(config), Err(RtpError::InvalidWorlds));
        let config = RtpConfig {
            blocked_biomes: vec![" ".to_owned()],
            ..RtpConfig::default()
        };
        assert_eq!(service.set_config(config), Err(RtpError::InvalidBiomes));
        ok(service.set_config(RtpConfig::default()));
        assert!(service.config().world_allowed("world"));
        assert!(!service.config().world_allowed("world_nether"));
    }

    #[test]
    fn teleport_radius_cost_and_cooldown() {
        let config = RtpConfig {
            min_radius: 100,
            max_radius: 200,
            border_radius: 250,
            cooldown_ms: 1_000,
            cost: 50,
            ..RtpConfig::default()
        };
        let service = RtpService::with_seed(config, 42);
        let player = PlayerId::new(8);

        assert_eq!(
            service.teleport_simple(player, "world", "plains", 10),
            Err(RtpError::InsufficientFunds)
        );
        service.credit(player, 120);
        let result = ok(service.teleport_simple(player, "world", "plains", 100));
        assert!(result.x.abs() <= 250);
        assert!(result.z.abs() <= 250);
        assert_eq!(result.cost, 50);
        assert_eq!(service.balance(player), 70);
        assert_eq!(service.cooldown_remaining_ms(player, 300), 800);
        assert_eq!(
            service.teleport_simple(player, "world", "plains", 500),
            Err(RtpError::OnCooldown)
        );
        assert_eq!(
            service.teleport_simple(player, "world_nether", "nether_wastes", 2_000),
            Err(RtpError::WorldNotAllowed)
        );
        ok(service.teleport_simple(player, "world", "plains", 1_100));
        assert_eq!(service.balance(player), 20);
        assert_eq!(service.panel_snapshot().total_teleports, 2);
        assert_eq!(service.panel_snapshot().total_spent, 100);
        assert_eq!(service.panel_snapshot().cooldown_rejections, 1);
    }

    #[test]
    fn biome_filter_and_probe_retries() {
        let config = RtpConfig {
            min_radius: 50,
            max_radius: 100,
            border_radius: 100,
            cost: 0,
            max_attempts: 3,
            blocked_biomes: vec!["ocean".to_owned()],
            ..RtpConfig::default()
        };
        let service = RtpService::with_seed(config, 7);
        let player = PlayerId::new(2);

        let mut calls = 0u32;
        let result = ok(service.teleport(player, "world", 1, |_, _| {
            calls += 1;
            match calls {
                1 => None,
                2 => Some("ocean".to_owned()),
                _ => Some("plains".to_owned()),
            }
        }));
        assert_eq!(result.attempts, 3);
        assert_eq!(result.biome, "plains");
        assert_eq!(calls, 3);

        let failure = service.teleport(PlayerId::new(3), "world", 1, |_, _| {
            Some("ocean".to_owned())
        });
        assert_eq!(failure, Err(RtpError::NoSafeLocation));
        assert_eq!(service.panel_snapshot().no_safe_location, 1);
    }

    #[test]
    fn config_toml_round_trip_and_crash_restart() {
        use sunrise_plugin_sdk::config::MemoryConfigStore;
        let store = MemoryConfigStore::new();
        let config = RtpConfig {
            max_radius: 900,
            cost: 25,
            warmup_ms: 500,
            ..RtpConfig::default()
        };
        ok(save_config(&store, &config));
        let loaded = ok(load_config(&store));
        assert_eq!(loaded.max_radius, 900);
        assert_eq!(loaded.max_radius, config.max_radius);
        assert_eq!(loaded.cost, 25);
        assert_eq!(loaded.warmup_ms, 500);
        let service = RtpService::with_seed(config.clone(), 11);
        ok(service.set_config(config));
        let player = PlayerId::new(9);
        service.credit(player, 100);
        ok(service.teleport_simple(player, "world", "plains", 0));
        service.record_vault_outcome(true, 25);

        let dir = std::env::temp_dir().join(format!("sunrise-rtp-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ok(std::fs::create_dir_all(&dir));
        service.set_data_dir(dir.clone());
        ok(service.persist_state());
        let restarted = RtpService::new();
        restarted.set_data_dir(dir.clone());
        assert!(ok(restarted.load_state()));
        assert_eq!(restarted.panel_snapshot().total_teleports, 1);
        assert_eq!(restarted.panel_snapshot().total_spent, 25);
        assert_eq!(restarted.panel_snapshot().vault_paid, 25);
        assert_eq!(restarted.balance(player), 75);
        ok(restarted.reload_config(&store));
        assert_eq!(restarted.config().warmup_ms, 500);
        service.begin_warmup(player, 1_000);
        assert_eq!(service.warmup_started_at(player), Some(1_000));
        assert!(service.clear_warmup(player));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_and_lifecycle() {
        let service = RtpService::new();
        service.credit(PlayerId::new(1), 500);
        ok(service.teleport_simple(PlayerId::new(1), "world", "plains", 0));
        let snapshot = service.panel_snapshot();
        assert_eq!(snapshot.plugin, PLUGIN_NAME);
        assert_eq!(snapshot.total_teleports, 1);
        let value: serde_json::Value = ok(serde_json::from_str(&service.panel_snapshot_json()));
        assert_eq!(value["plugin"], PLUGIN_NAME);
        assert_eq!(value["total_teleports"], 1);
        let _ = format!("{:?}", service.panel_descriptor());

        let dir =
            std::env::temp_dir().join(format!("sunrise-rtp-lifecycle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        let mut manager = PluginManager::new();
        assert!(manager.register(Box::new(SunriseRtpPlugin::new())).is_ok());
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn per_world_center_groups_protection_and_effects_config() {
        use std::sync::Arc;
        struct AlwaysProtected;
        impl ProtectionProvider for AlwaysProtected {
            fn is_protected(&self, _world: &str, _x: i32, _z: i32) -> bool {
                true
            }
        }
        let mut profiles = BTreeMap::new();
        profiles.insert(
            "world_nether".to_owned(),
            WorldRtpSettings {
                min_radius: Some(50),
                max_radius: Some(50),
                center_x: 1_000,
                center_z: -500,
                cooldown_group: "nether".to_owned(),
            },
        );
        let mut groups = BTreeMap::new();
        groups.insert("nether".to_owned(), 2_000);
        let config = RtpConfig {
            cost: 0,
            warmup_ms: 0,
            allowed_worlds: vec!["world_nether".to_owned()],
            world_profiles: profiles,
            cooldown_groups: groups,
            protected_zones: vec![ProtectedZone {
                world: "world_nether".to_owned(),
                min_x: 500,
                max_x: 510,
                min_z: 0,
                max_z: 10,
            }],
            blocked_blocks: vec!["bedrock".to_owned()],
            ..RtpConfig::default()
        };
        ok(config.validate());
        let service = RtpService::with_seed(config.clone(), 99);
        let player = PlayerId::new(3);
        let result = ok(service.teleport_simple(player, "world_nether", "nether_wastes", 100));
        assert!((result.x - 1_000).abs() <= 50);
        assert!((result.z + 500).abs() <= 50);
        assert_eq!(
            service.cooldown_remaining_ms_for(player, "world_nether", 600),
            1_500
        );
        assert_eq!(
            service.teleport_simple(player, "world_nether", "nether_wastes", 1_000),
            Err(RtpError::OnCooldown)
        );
        assert!(config.block_blocked("minecraft:bedrock"));
        assert!(!config.block_blocked("minecraft:stone"));
        assert!(config.in_protected_zone("world_nether", 505, 5));

        let mut protected = config;
        protected.cooldown_ms = 0;
        protected.blocked_blocks.clear();
        protected.protected_zones = vec![ProtectedZone {
            world: "world_nether".to_owned(),
            min_x: -100_000,
            max_x: 100_000,
            min_z: -100_000,
            max_z: 100_000,
        }];
        structured_protected_check(&protected);
        protected.protected_zones.clear();
        let service2 = RtpService::with_seed(protected, 5);
        service2.set_protection_provider(Arc::new(AlwaysProtected));
        assert_eq!(
            service2.teleport_simple(PlayerId::new(4), "world_nether", "nether_wastes", 0),
            Err(RtpError::NoSafeLocation)
        );
    }

    fn structured_protected_check(config: &RtpConfig) {
        let service = RtpService::with_seed(config.clone(), 77);
        assert_eq!(
            service.teleport_simple(PlayerId::new(5), "world_nether", "nether_wastes", 0),
            Err(RtpError::NoSafeLocation)
        );
    }

    #[test]
    fn environment_safe_y_algorithms_for_nether_and_end() {
        use sunrise_plugin_sdk::item::MaterialId;
        use sunrise_plugin_sdk::pdc::NamespacedKey;
        use sunrise_plugin_sdk::world::{MockWorld, World};
        let id = ok(WorldId::new("world_nether"));
        let mut world = MockWorld::new(id);
        world.set_environment(Environment::Nether);
        let stone =
            sunrise_plugin_sdk::world::BlockState::new(ok(MaterialId::minecraft("netherrack")));
        ok(world.set_block(BlockPos::new(1, 40, 1), stone));
        world.set_biome(
            BlockPos::new(1, 41, 1),
            ok(NamespacedKey::minecraft("nether_wastes")),
        );
        let (y, biome) =
            match RtpService::safe_y_at_with_blocks(&world, 1, 1, &["bedrock".to_owned()]) {
                Some(value) => value,
                None => panic!("expected safe nether y"),
            };
        assert_eq!(y, 41);
        assert!(biome.contains("nether_wastes"));

        let end_id = ok(WorldId::new("world_the_end"));
        let mut end = MockWorld::new(end_id);
        end.set_environment(Environment::TheEnd);
        let end_stone =
            sunrise_plugin_sdk::world::BlockState::new(ok(MaterialId::minecraft("end_stone")));
        ok(end.set_block(BlockPos::new(2, 60, 2), end_stone));
        end.set_biome(
            BlockPos::new(2, 61, 2),
            ok(NamespacedKey::minecraft("the_end")),
        );
        assert_eq!(
            RtpService::safe_y_at_with_blocks(&end, 2, 2, &[]).map(|(y, _)| y),
            Some(61)
        );
    }
}
