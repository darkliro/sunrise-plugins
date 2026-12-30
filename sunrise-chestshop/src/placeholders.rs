//! PlaceholderAPI expansion exposing ChestShop statistics as `%chestshop_*%`.

use std::collections::BTreeSet;
use std::sync::{Arc, LazyLock};

use sunrise_papi::sdk_plugin::PapiService;
use sunrise_papi::{Expansion, ExpansionType, PapiConfig, PlaceholderContext, RegistrationContext};
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::prelude::ServerContext;

use crate::{PLUGIN_NAME, ShopService};

pub const EXPANSION_IDENTIFIER: &str = "chestshop";

static PLACEHOLDERS: LazyLock<Vec<String>> = LazyLock::new(|| {
    [
        "shops",
        "admin_shops",
        "total_stock",
        "transactions",
        "units_transacted",
        "total_gross",
        "total_tax",
        "total_commission",
        "tax_percent",
        "commission_percent",
        "vault_trades",
        "vault_failures",
        "player_shops",
        "player_stock",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
});

#[must_use]
pub fn resolve_chestshop_placeholder(
    service: &ShopService,
    player: Option<PlayerId>,
    params: &str,
) -> Option<String> {
    let params = params.trim().to_ascii_lowercase();
    let snapshot = service.panel_snapshot();
    match params.as_str() {
        "shops" => Some(snapshot.shops.to_string()),
        "admin_shops" => Some(service.admin_shop_count().to_string()),
        "total_stock" => Some(snapshot.total_stock.to_string()),
        "transactions" => Some(snapshot.total_transactions.to_string()),
        "units_transacted" => Some(snapshot.units_transacted.to_string()),
        "total_gross" => Some(snapshot.total_gross.to_string()),
        "total_tax" => Some(snapshot.total_tax.to_string()),
        "total_commission" => Some(snapshot.total_commission.to_string()),
        "tax_percent" => Some(snapshot.tax_percent.to_string()),
        "commission_percent" => Some(snapshot.commission_percent.to_string()),
        "vault_trades" => Some(snapshot.vault_trades.to_string()),
        "vault_failures" => Some(snapshot.vault_failures.to_string()),
        "player_shops" => {
            let player = player?;
            let shops = service
                .list_shops()
                .into_iter()
                .filter(|shop| shop.owner == player && !shop.admin)
                .count();
            Some(shops.to_string())
        }
        "player_stock" => {
            let player = player?;
            let stock: u64 = service
                .list_shops()
                .into_iter()
                .filter(|shop| shop.owner == player && !shop.admin)
                .map(|shop| u64::from(shop.stock))
                .sum();
            Some(stock.to_string())
        }
        _ => None,
    }
}

pub struct ChestShopExpansion {
    service: Arc<ShopService>,
}

impl ChestShopExpansion {
    #[must_use]
    pub fn new(service: Arc<ShopService>) -> Self {
        Self { service }
    }
}

impl Expansion for ChestShopExpansion {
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
        resolve_chestshop_placeholder(&self.service, player, params)
    }
}

pub fn register_papi_expansion(
    papi: &PapiService,
    service: Arc<ShopService>,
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
        Arc::new(ChestShopExpansion::new(service)),
        ExpansionType::External,
        &context,
        &mut config,
    )
}

pub fn install_papi_expansion(server: &mut dyn ServerContext, service: Arc<ShopService>) -> bool {
    let Some(papi) = server.services().get::<Arc<PapiService>>() else {
        return false;
    };
    register_papi_expansion(&papi, service).unwrap_or(false)
}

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
    fn expansion_registers_and_resolves_stats() {
        let service = Arc::new(ShopService::new());
        let owner = PlayerId::new(7);
        let shop = service
            .create_shop(
                owner,
                "diamond",
                100,
                40,
                10,
                crate::ShopLocation {
                    world: "world".to_owned(),
                    x: 0,
                    y: 64,
                    z: 0,
                },
            )
            .expect("shop creation");
        let _ = shop;
        let papi = PapiService::new();
        assert!(register_papi_expansion(&papi, Arc::clone(&service)).unwrap_or(false));
        let snapshot = PlayerSnapshot {
            id: 7,
            ..PlayerSnapshot::default()
        };
        assert_eq!(
            papi.resolve(&ServerSnapshot::default(), None, "%chestshop_shops%"),
            "1"
        );
        assert_eq!(
            papi.resolve(
                &ServerSnapshot::default(),
                Some(&snapshot),
                "%chestshop_player_shops%"
            ),
            "1"
        );
        assert!(papi.registry().unregister(EXPANSION_IDENTIFIER));
    }
}
