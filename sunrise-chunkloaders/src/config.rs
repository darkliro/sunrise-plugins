//! Persistent plugin configuration loaded through the SDK `ConfigStore`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::config::ConfigStore;
use sunrise_plugin_sdk::error::{SdkError, SdkResult};

pub const CONFIG_PATH: &str = "chunkloaders.toml";
pub const DEFAULT_MAX_LOADERS: usize = 64;
pub const DEFAULT_MAX_PER_WORLD: usize = 32;
pub const DEFAULT_OWNER_OFFLINE_GRACE_SECONDS: u64 = 300;
pub const DEFAULT_MAX_LIFETIME_SECONDS: u64 = 2_592_000;
pub const MAX_OWNER_OFFLINE_GRACE_SECONDS: u64 = 2_592_000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChunkLoadersConfig {
    pub enabled: bool,
    pub auto_resync: bool,
    pub max_loaders: usize,
    pub max_per_world: usize,
    /// Optional per-world caps overriding `max_per_world` (still bounded by `max_loaders`).
    pub per_world_caps: BTreeMap<String, usize>,
    pub expire_when_owner_offline: bool,
    pub owner_offline_grace_seconds: u64,
    pub max_duration_seconds: u64,
    pub max_fuel_seconds: u64,
    pub default_duration_seconds: u64,
    pub default_fuel_seconds: u64,
}

impl Default for ChunkLoadersConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_resync: true,
            max_loaders: DEFAULT_MAX_LOADERS,
            max_per_world: DEFAULT_MAX_PER_WORLD,
            per_world_caps: BTreeMap::new(),
            expire_when_owner_offline: true,
            owner_offline_grace_seconds: DEFAULT_OWNER_OFFLINE_GRACE_SECONDS,
            max_duration_seconds: DEFAULT_MAX_LIFETIME_SECONDS,
            max_fuel_seconds: DEFAULT_MAX_LIFETIME_SECONDS,
            default_duration_seconds: 0,
            default_fuel_seconds: 0,
        }
    }
}

impl ChunkLoadersConfig {
    #[must_use]
    pub fn normalized(mut self) -> Self {
        self.max_loaders = self.max_loaders.clamp(1, 4096);
        self.max_per_world = self.max_per_world.clamp(1, self.max_loaders);
        let max_loaders = self.max_loaders;
        let mut caps = BTreeMap::new();
        for (world, cap) in self.per_world_caps {
            let world = world.trim().to_ascii_lowercase();
            if !world.is_empty() && !world.chars().any(char::is_control) && cap > 0 {
                caps.insert(world, cap.clamp(1, max_loaders));
            }
        }
        self.per_world_caps = caps;
        self.owner_offline_grace_seconds = self
            .owner_offline_grace_seconds
            .min(MAX_OWNER_OFFLINE_GRACE_SECONDS);
        self.max_duration_seconds = self
            .max_duration_seconds
            .clamp(60, DEFAULT_MAX_LIFETIME_SECONDS);
        self.max_fuel_seconds = self
            .max_fuel_seconds
            .clamp(60, DEFAULT_MAX_LIFETIME_SECONDS);
        self.default_duration_seconds = if self.default_duration_seconds == 0 {
            0
        } else {
            self.default_duration_seconds
                .clamp(1, self.max_duration_seconds)
        };
        self.default_fuel_seconds = if self.default_fuel_seconds == 0 {
            0
        } else {
            self.default_fuel_seconds.clamp(1, self.max_fuel_seconds)
        };
        self
    }

    #[must_use]
    pub fn world_cap(&self, world: &str) -> usize {
        self.per_world_caps
            .get(&world.trim().to_ascii_lowercase())
            .copied()
            .unwrap_or(self.max_per_world)
            .min(self.max_loaders)
    }
}

/// Loads `chunkloaders.toml` from the plugin-scoped store, returning defaults when absent.
pub fn load_config(store: &dyn ConfigStore) -> SdkResult<ChunkLoadersConfig> {
    match store.load_raw(CONFIG_PATH)? {
        Some(raw) => toml::from_str::<ChunkLoadersConfig>(&raw)
            .map(ChunkLoadersConfig::normalized)
            .map_err(|err| SdkError::ConfigError(format!("invalid {CONFIG_PATH}: {err}"))),
        None => Ok(ChunkLoadersConfig::default().normalized()),
    }
}

/// Serializes and stores the configuration atomically through `ConfigStore`.
pub fn save_config(store: &dyn ConfigStore, config: &ChunkLoadersConfig) -> SdkResult<()> {
    let normalized = config.clone().normalized();
    let raw = toml::to_string(&normalized)
        .map_err(|err| SdkError::ConfigError(format!("failed to render {CONFIG_PATH}: {err}")))?;
    store.save_raw(CONFIG_PATH, &raw)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use sunrise_plugin_sdk::config::MemoryConfigStore;

    #[test]
    fn defaults_and_round_trip_are_normalized() -> SdkResult<()> {
        let store = MemoryConfigStore::new();
        let mut caps = BTreeMap::new();
        caps.insert(" Overworld ".to_owned(), 99_999);
        let config = ChunkLoadersConfig {
            max_loaders: 0,
            max_per_world: 99,
            per_world_caps: caps,
            owner_offline_grace_seconds: 99_999_999,
            max_duration_seconds: 1,
            max_fuel_seconds: 1,
            default_duration_seconds: 0,
            default_fuel_seconds: 0,
            ..ChunkLoadersConfig::default()
        };
        let normalized = config.normalized();
        assert_eq!(normalized.max_loaders, 1);
        assert_eq!(normalized.max_per_world, 1);
        assert_eq!(normalized.world_cap("overworld"), 1);
        assert_eq!(normalized.world_cap("nether"), 1);
        assert_eq!(
            normalized.owner_offline_grace_seconds,
            MAX_OWNER_OFFLINE_GRACE_SECONDS
        );
        assert_eq!(normalized.max_duration_seconds, 60);
        save_config(&store, &normalized)?;
        assert_eq!(load_config(&store)?, normalized);
        Ok(())
    }

    #[test]
    fn per_world_caps_override_default_and_are_bounded() {
        let mut caps = BTreeMap::new();
        caps.insert("overworld".to_owned(), 12);
        caps.insert("nether".to_owned(), 500);
        let config = ChunkLoadersConfig {
            max_loaders: 40,
            max_per_world: 8,
            per_world_caps: caps,
            ..ChunkLoadersConfig::default()
        }
        .normalized();
        assert_eq!(config.world_cap("overworld"), 12);
        assert_eq!(config.world_cap("NETHER"), 40);
        assert_eq!(config.world_cap("end"), 8);
    }
}
