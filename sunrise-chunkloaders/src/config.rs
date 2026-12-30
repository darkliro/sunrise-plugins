//! Persistent plugin configuration loaded through the SDK `ConfigStore`.

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::config::ConfigStore;
use sunrise_plugin_sdk::error::{SdkError, SdkResult};

pub const CONFIG_PATH: &str = "chunkloaders.toml";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChunkLoadersConfig {
    pub enabled: bool,
    pub auto_resync: bool,
    pub max_loaders: usize,
    pub max_per_world: usize,
}

impl Default for ChunkLoadersConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_resync: true,
            max_loaders: 64,
            max_per_world: 32,
        }
    }
}

impl ChunkLoadersConfig {
    #[must_use]
    pub fn normalized(mut self) -> Self {
        self.max_loaders = self.max_loaders.clamp(1, 4096);
        self.max_per_world = self.max_per_world.clamp(1, self.max_loaders);
        self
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
        let config = ChunkLoadersConfig {
            max_loaders: 0,
            max_per_world: 99,
            ..ChunkLoadersConfig::default()
        };
        let normalized = config.normalized();
        assert_eq!(normalized.max_loaders, 1);
        assert_eq!(normalized.max_per_world, 1);
        save_config(&store, &normalized)?;
        assert_eq!(load_config(&store)?, normalized);
        Ok(())
    }
}
