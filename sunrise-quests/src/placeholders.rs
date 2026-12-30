//! PlaceholderAPI expansion exposing quest state as `%quests_*%`.

use std::collections::BTreeSet;
use std::sync::{Arc, LazyLock};

use sunrise_papi::sdk_plugin::PapiService;
use sunrise_papi::{Expansion, ExpansionType, PapiConfig, PlaceholderContext, RegistrationContext};
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::prelude::ServerContext;

use crate::{PLUGIN_NAME, QuestPeriod, QuestsService};

pub const EXPANSION_IDENTIFIER: &str = "quests";

static PLACEHOLDERS: LazyLock<Vec<String>> = LazyLock::new(|| {
    [
        "total",
        "daily_active",
        "weekly_active",
        "completed_count",
        "chain_count",
        "party_size",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
});

/// Resolves a `%quests_<params>%` placeholder against the live service.
#[must_use]
pub fn resolve_quests_placeholder(
    service: &QuestsService,
    player: Option<PlayerId>,
    params: &str,
) -> Option<String> {
    let params = params.trim().to_ascii_lowercase();
    let player = player?;
    match params.as_str() {
        "total" => return Some(service.quests_for(player).len().to_string()),
        "daily_active" => {
            return Some(
                service
                    .quests_for(player)
                    .iter()
                    .filter(|quest| quest.period == QuestPeriod::Daily)
                    .count()
                    .to_string(),
            );
        }
        "weekly_active" => {
            return Some(
                service
                    .quests_for(player)
                    .iter()
                    .filter(|quest| quest.period == QuestPeriod::Weekly)
                    .count()
                    .to_string(),
            );
        }
        "completed_count" => return Some(service.completed_quest_count(player).to_string()),
        "chain_count" => return Some(service.chain_progress(player).len().to_string()),
        "party_size" => return Some(service.party_members(player).len().to_string()),
        _ => {}
    }
    if let Some(rest) = params.strip_prefix("chain_")
        && let Some((chain_id, field)) = rest.rsplit_once('_')
    {
        let progress = service
            .chain_progress(player)
            .into_iter()
            .find(|chain| chain.id.eq_ignore_ascii_case(chain_id))?;
        return match field {
            "step" => Some(progress.current_step.to_string()),
            "total" => Some(progress.steps.len().to_string()),
            "completed" => Some(if progress.completed { "yes" } else { "no" }.to_owned()),
            _ => None,
        };
    }
    if let Some(rest) = params.strip_prefix("progress_") {
        let quest = service
            .quests_for(player)
            .into_iter()
            .find(|quest| quest.id.eq_ignore_ascii_case(rest))?;
        return Some(quest.progress.to_string());
    }
    if let Some(rest) = params.strip_prefix("amount_") {
        let quest = service
            .quests_for(player)
            .into_iter()
            .find(|quest| quest.id.eq_ignore_ascii_case(rest))?;
        return Some(quest.amount.to_string());
    }
    if let Some(rest) = params.strip_prefix("status_") {
        let quest = service
            .quests_for(player)
            .into_iter()
            .find(|quest| quest.id.eq_ignore_ascii_case(rest))?;
        let status = if quest.claimed {
            "claimed"
        } else if quest.completed {
            "ready"
        } else {
            "active"
        };
        return Some(status.to_owned());
    }
    None
}

/// PAPI expansion adapter for [`resolve_quests_placeholder`].
pub struct QuestsExpansion {
    service: Arc<QuestsService>,
}

impl QuestsExpansion {
    #[must_use]
    pub fn new(service: Arc<QuestsService>) -> Self {
        Self { service }
    }
}

impl Expansion for QuestsExpansion {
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
        resolve_quests_placeholder(&self.service, player, params)
    }
}

/// Registers the expansion into an already-created PAPI service.
pub fn register_papi_expansion(
    papi: &PapiService,
    service: Arc<QuestsService>,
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
        Arc::new(QuestsExpansion::new(service)),
        ExpansionType::External,
        &context,
        &mut config,
    )
}

/// Registers the expansion when `sunrise-papi` is present in the host.
pub fn install_papi_expansion(server: &mut dyn ServerContext, service: Arc<QuestsService>) -> bool {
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
    use crate::{QuestChainDefinition, QuestDefinition, QuestKind, QuestsConfig};

    #[test]
    fn expansion_registers_and_resolves_quest_placeholders() {
        let service = Arc::new(QuestsService::new());
        service
            .apply_config(QuestsConfig {
                quests: vec![
                    QuestDefinition {
                        id: "step1".to_owned(),
                        name: "Step 1".to_owned(),
                        kind: QuestKind::Break,
                        target: "*".to_owned(),
                        amount: 1,
                        period: QuestPeriod::Daily,
                        reward_coins: 10,
                        reward_xp: 5,
                    },
                    QuestDefinition {
                        id: "step2".to_owned(),
                        name: "Step 2".to_owned(),
                        kind: QuestKind::Break,
                        target: "*".to_owned(),
                        amount: 1,
                        period: QuestPeriod::Daily,
                        reward_coins: 10,
                        reward_xp: 5,
                    },
                ],
                chains: vec![QuestChainDefinition {
                    id: "chain".to_owned(),
                    name: "Chain".to_owned(),
                    steps: vec!["step1".to_owned(), "step2".to_owned()],
                    reward_coins: 100,
                    reward_xp: 50,
                }],
                ..QuestsConfig::default()
            })
            .unwrap();
        let player = PlayerId::new(7);
        service.record_event(player, QuestKind::Break, "stone");
        service.claim(player, "step1").unwrap();
        let papi = PapiService::new();
        assert!(register_papi_expansion(&papi, Arc::clone(&service)).unwrap());
        assert!(papi.registry().is_registered(EXPANSION_IDENTIFIER));
        let snapshot = PlayerSnapshot {
            id: 7,
            ..PlayerSnapshot::default()
        };
        assert_eq!(
            papi.resolve(
                &ServerSnapshot::default(),
                Some(&snapshot),
                "%quests_total%"
            ),
            "2"
        );
        assert_eq!(
            papi.resolve(
                &ServerSnapshot::default(),
                Some(&snapshot),
                "%quests_completed_count%"
            ),
            "1"
        );
        assert_eq!(
            papi.resolve(
                &ServerSnapshot::default(),
                Some(&snapshot),
                "%quests_chain_chain_step%"
            ),
            "1"
        );
        assert_eq!(
            papi.resolve(
                &ServerSnapshot::default(),
                Some(&snapshot),
                "%quests_status_step1%"
            ),
            "claimed"
        );
        assert!(papi.registry().unregister(EXPANSION_IDENTIFIER));
    }
}
