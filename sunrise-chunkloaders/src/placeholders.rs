//! PlaceholderAPI expansion exposing chunk-loader state as `%chunkloaders_*%`.

use std::collections::BTreeSet;
use std::sync::{Arc, LazyLock};

use sunrise_papi::sdk_plugin::PapiService;
use sunrise_papi::{Expansion, ExpansionType, PapiConfig, PlaceholderContext, RegistrationContext};
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::prelude::ServerContext;

use crate::{ChunkLoadersService, PLUGIN_NAME};

pub const EXPANSION_IDENTIFIER: &str = "chunkloaders";

static PLACEHOLDERS: LazyLock<Vec<String>> = LazyLock::new(|| {
    [
        "count",
        "loaders",
        "active",
        "frozen",
        "max",
        "max_per_world",
        "owned",
        "status",
        "world_<world>",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
});

/// Resolves a `%chunkloaders_<params>%` placeholder against the live service.
#[must_use]
pub fn resolve_chunkloaders_placeholder(
    service: &ChunkLoadersService,
    player: Option<PlayerId>,
    params: &str,
) -> Option<String> {
    let params = params.trim().to_ascii_lowercase();
    match params.as_str() {
        "count" | "loaders" => Some(service.status().loaders.to_string()),
        "active" | "tickets" => Some(service.status().active_tickets.to_string()),
        "frozen" => Some(service.status().frozen_loaders.to_string()),
        "max" | "max_loaders" => Some(service.status().config.max_loaders.to_string()),
        "max_per_world" => Some(service.status().config.max_per_world.to_string()),
        "owned" | "owned_count" => {
            let player = player?;
            Some(
                service
                    .loaders()
                    .into_iter()
                    .filter(|loader| loader.owner == Some(player))
                    .count()
                    .to_string(),
            )
        }
        "status" => Some(
            if service.status().config.enabled {
                "enabled"
            } else {
                "disabled"
            }
            .to_owned(),
        ),
        _ => {
            let world = params.strip_prefix("world_")?;
            if world.is_empty() {
                return None;
            }
            Some(
                service
                    .loaders()
                    .into_iter()
                    .filter(|loader| loader.world.eq_ignore_ascii_case(world))
                    .count()
                    .to_string(),
            )
        }
    }
}

/// PAPI expansion adapter for [`resolve_chunkloaders_placeholder`].
pub struct ChunkLoadersExpansion {
    service: Arc<ChunkLoadersService>,
}

impl ChunkLoadersExpansion {
    #[must_use]
    pub fn new(service: Arc<ChunkLoadersService>) -> Self {
        Self { service }
    }
}

impl Expansion for ChunkLoadersExpansion {
    fn identifier(&self) -> &str {
        EXPANSION_IDENTIFIER
    }

    fn author(&self) -> &str {
        "darkliro"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn name(&self) -> &str {
        PLUGIN_NAME
    }

    fn placeholders(&self) -> &[String] {
        &PLACEHOLDERS
    }

    fn on_request(&self, context: &PlaceholderContext<'_>, params: &str) -> Option<String> {
        let player = context.player.map(|player| PlayerId::new(player.id));
        resolve_chunkloaders_placeholder(&self.service, player, params)
    }
}

/// Registers the expansion into an already-created PAPI service.
pub fn register_papi_expansion(
    papi: &PapiService,
    service: Arc<ChunkLoadersService>,
) -> Result<bool, sunrise_papi::PapiError> {
    if papi.registry().is_registered(EXPANSION_IDENTIFIER) {
        return Ok(true);
    }
    let mut config: PapiConfig = (*papi.config()).clone();
    let enabled = BTreeSet::new();
    let context = RegistrationContext {
        enabled_plugins: &enabled,
        server_version: env!("CARGO_PKG_VERSION"),
    };
    papi.registry().register(
        Arc::new(ChunkLoadersExpansion::new(service)),
        ExpansionType::External,
        &context,
        &mut config,
    )
}

/// Registers the expansion when `sunrise-papi` is present in the host.
pub fn install_papi_expansion(
    server: &mut dyn ServerContext,
    service: Arc<ChunkLoadersService>,
) -> bool {
    let Some(papi) = server.services().get::<Arc<PapiService>>() else {
        return false;
    };
    register_papi_expansion(&papi, service).unwrap_or(false)
}

/// Removes the expansion from `sunrise-papi` when present.
pub fn unregister_papi_expansion(server: &mut dyn ServerContext) -> bool {
    let Some(papi) = server.services().get::<Arc<PapiService>>() else {
        return false;
    };
    papi.registry().unregister(EXPANSION_IDENTIFIER)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::path::PathBuf;

    use sunrise_papi::{PlayerSnapshot, ServerSnapshot};
    use sunrise_plugin_sdk::live_host::LiveServerHost;
    use sunrise_plugin_sdk::world::MockWorld;

    use super::*;
    use sunrise_plugin_sdk::identity::WorldId;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sunrise-chunkloaders-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn owner() -> sunrise_plugin_sdk::chunk_world::ChunkTicketOwner {
        let mut host = LiveServerHost::new();
        host.plugin_context(PLUGIN_NAME).chunk_ticket_owner()
    }

    #[test]
    fn placeholder_resolver_reports_counts_and_worlds() {
        let service = ChunkLoadersService::new();
        let dir = temp_dir("placeholder");
        service.set_data_dir(dir.clone());
        service.set_host_binding(owner());
        let mut host = LiveServerHost::new();
        host.server_mut()
            .add_world(MockWorld::new(WorldId::new("overworld").expect("world")));
        service
            .add_loader(&mut host, "overworld", 1, 2, "base")
            .expect("loader");
        assert_eq!(
            resolve_chunkloaders_placeholder(&service, None, "count").as_deref(),
            Some("1")
        );
        assert_eq!(
            resolve_chunkloaders_placeholder(&service, None, "active").as_deref(),
            Some("1")
        );
        assert_eq!(
            resolve_chunkloaders_placeholder(&service, None, "world_overworld").as_deref(),
            Some("1")
        );
        assert_eq!(
            resolve_chunkloaders_placeholder(&service, None, "world_nether").as_deref(),
            Some("0")
        );
        assert_eq!(
            resolve_chunkloaders_placeholder(&service, None, "status").as_deref(),
            Some("enabled")
        );
        assert_eq!(
            resolve_chunkloaders_placeholder(&service, None, "owned"),
            None
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn owned_placeholder_counts_player_loaders() {
        let service = ChunkLoadersService::new();
        let dir = temp_dir("owned-placeholder");
        service.set_data_dir(dir.clone());
        service.set_host_binding(owner());
        let mut host = LiveServerHost::new();
        host.server_mut()
            .add_world(MockWorld::new(WorldId::new("overworld").expect("world")));
        let player = PlayerId::new(7);
        service
            .add_loader_owned(
                &mut host,
                "overworld",
                0,
                0,
                "mine",
                Some((player, "Alex")),
                None,
                None,
            )
            .expect("loader");
        assert_eq!(
            resolve_chunkloaders_placeholder(&service, Some(player), "owned").as_deref(),
            Some("1")
        );
        assert_eq!(
            resolve_chunkloaders_placeholder(&service, Some(PlayerId::new(8)), "owned").as_deref(),
            Some("0")
        );
        assert_eq!(service.status().loaders, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn expansion_registers_and_resolves_through_papi() {
        let service = Arc::new(ChunkLoadersService::new());
        let papi = PapiService::new();
        assert!(register_papi_expansion(&papi, Arc::clone(&service)).unwrap());
        assert!(papi.registry().is_registered(EXPANSION_IDENTIFIER));
        let rendered = papi.resolve(
            &ServerSnapshot::default(),
            Some(&PlayerSnapshot {
                id: 3,
                ..PlayerSnapshot::default()
            }),
            "%chunkloaders_count%",
        );
        assert_eq!(rendered, "0");
        assert!(papi.registry().unregister(EXPANSION_IDENTIFIER));
    }
}
