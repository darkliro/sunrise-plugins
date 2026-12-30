//! PlaceholderAPI expansion exposing clan state as `%clan_*%`.

use std::collections::BTreeSet;
use std::sync::{Arc, LazyLock};

use sunrise_papi::sdk_plugin::PapiService;
use sunrise_papi::{Expansion, ExpansionType, PapiConfig, PlaceholderContext, RegistrationContext};
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::prelude::ServerContext;

use crate::{ClanService, PLUGIN_NAME};

pub const EXPANSION_IDENTIFIER: &str = "clan";

static PLACEHOLDERS: LazyLock<Vec<String>> = LazyLock::new(|| {
    [
        "tag", "name", "role", "level", "xp", "bank", "kills", "deaths", "kdr", "members",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
});

/// Resolves a `%clan_<params>%` placeholder against the live service.
#[must_use]
pub fn resolve_clan_placeholder(
    service: &ClanService,
    player: Option<PlayerId>,
    params: &str,
) -> Option<String> {
    let params = params.trim().to_ascii_lowercase();
    match params.as_str() {
        "tag" => Some(
            player
                .and_then(|player| service.player_clan_summary(player))
                .map(|summary| summary.tag)
                .unwrap_or_default(),
        ),
        "name" => Some(
            player
                .and_then(|player| service.clan_of(player))
                .unwrap_or_default(),
        ),
        "role" => Some(
            player
                .and_then(|player| service.player_role(player))
                .map(|role| role.as_str().to_owned())
                .unwrap_or_default(),
        ),
        "level" => Some(
            player
                .and_then(|player| service.player_clan_summary(player))
                .map(|summary| summary.level.to_string())
                .unwrap_or_else(|| "0".to_owned()),
        ),
        "xp" => Some(
            player
                .and_then(|player| service.player_clan_summary(player))
                .map(|summary| summary.xp.to_string())
                .unwrap_or_else(|| "0".to_owned()),
        ),
        "bank" => Some(
            player
                .and_then(|player| service.player_clan_summary(player))
                .map(|summary| summary.bank.to_string())
                .unwrap_or_else(|| "0".to_owned()),
        ),
        "kills" => Some(
            player
                .and_then(|player| service.player_clan_summary(player))
                .map(|summary| summary.kills.to_string())
                .unwrap_or_else(|| "0".to_owned()),
        ),
        "deaths" => Some(
            player
                .and_then(|player| service.player_clan_summary(player))
                .map(|summary| summary.deaths.to_string())
                .unwrap_or_else(|| "0".to_owned()),
        ),
        "kdr" => Some(
            player
                .and_then(|player| service.player_clan_summary(player))
                .map(|summary| format!("{:.2}", summary.kdr))
                .unwrap_or_else(|| "0.00".to_owned()),
        ),
        "members" => Some(
            player
                .and_then(|player| service.player_clan_summary(player))
                .map(|summary| summary.members.to_string())
                .unwrap_or_else(|| "0".to_owned()),
        ),
        _ => None,
    }
}

/// PAPI expansion adapter for [`resolve_clan_placeholder`].
pub struct ClanExpansion {
    service: Arc<ClanService>,
}

impl ClanExpansion {
    #[must_use]
    pub fn new(service: Arc<ClanService>) -> Self {
        Self { service }
    }
}

impl Expansion for ClanExpansion {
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
        resolve_clan_placeholder(&self.service, player, params)
    }
}

/// Registers the expansion into an already-created PAPI service.
pub fn register_papi_expansion(
    papi: &PapiService,
    service: Arc<ClanService>,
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
        Arc::new(ClanExpansion::new(service)),
        ExpansionType::External,
        &context,
        &mut config,
    )
}

/// Registers the expansion when `sunrise-papi` is present in the host.
pub fn install_papi_expansion(server: &mut dyn ServerContext, service: Arc<ClanService>) -> bool {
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
    use sunrise_papi::{PlayerSnapshot, ServerSnapshot};

    use super::*;

    #[test]
    fn expansion_registers_and_resolves_clan_placeholders() {
        let service = Arc::new(ClanService::new());
        let leader = PlayerId::new(7);
        service.create_clan(leader, "knights").unwrap();
        service.set_tag(leader, "KNT").unwrap();
        let papi = PapiService::new();
        assert!(register_papi_expansion(&papi, Arc::clone(&service)).unwrap());
        assert!(papi.registry().is_registered(EXPANSION_IDENTIFIER));
        let snapshot = PlayerSnapshot {
            id: 7,
            ..PlayerSnapshot::default()
        };
        assert_eq!(
            papi.resolve(&ServerSnapshot::default(), Some(&snapshot), "%clan_tag%"),
            "KNT"
        );
        assert_eq!(
            papi.resolve(&ServerSnapshot::default(), Some(&snapshot), "%clan_name%"),
            "knights"
        );
        assert_eq!(
            papi.resolve(&ServerSnapshot::default(), Some(&snapshot), "%clan_role%"),
            "leader"
        );
        assert_eq!(
            papi.resolve(&ServerSnapshot::default(), Some(&snapshot), "%clan_level%"),
            "1"
        );
        assert_eq!(
            resolve_clan_placeholder(&service, Some(PlayerId::new(99)), "name"),
            Some(String::new())
        );
        assert!(papi.registry().unregister(EXPANSION_IDENTIFIER));
    }
}
