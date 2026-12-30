//! PlaceholderAPI expansion exposing skill state as `%skills_*%`.

use std::collections::BTreeSet;
use std::sync::{Arc, LazyLock};

use sunrise_papi::sdk_plugin::PapiService;
use sunrise_papi::{Expansion, ExpansionType, PapiConfig, PlaceholderContext, RegistrationContext};
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::prelude::ServerContext;

use crate::{ActiveAbility, PLUGIN_NAME, Skill, SkillsService};

pub const EXPANSION_IDENTIFIER: &str = "skills";

static PLACEHOLDERS: LazyLock<Vec<String>> = LazyLock::new(|| {
    let mut keys: Vec<String> = [
        "total_level",
        "total_xp",
        "party_size",
        "top_overall_player",
        "top_overall_xp",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    for skill in Skill::ALL {
        let key = skill.name().to_ascii_lowercase();
        keys.push(format!("level_{key}"));
        keys.push(format!("xp_{key}"));
        keys.push(format!("top_{key}_player"));
        keys.push(format!("top_{key}_xp"));
        keys.push(format!("top_{key}_level"));
    }
    for ability in ActiveAbility::ALL {
        let key = ability.key();
        keys.push(format!("ability_{key}_active"));
        keys.push(format!("ability_{key}_cooldown"));
    }
    keys
});

fn skill_from_param(raw: &str) -> Option<Skill> {
    raw.parse::<Skill>().ok()
}

/// Resolves a `%skills_<params>%` placeholder against the live service.
#[must_use]
pub fn resolve_skills_placeholder(
    service: &SkillsService,
    player: Option<PlayerId>,
    params: &str,
) -> Option<String> {
    let params = params.trim().to_ascii_lowercase();
    if params == "total_level" {
        return Some(
            player
                .map(|player| service.player_skills(player).total_level.to_string())
                .unwrap_or_else(|| "0".to_owned()),
        );
    }
    if params == "total_xp" {
        return Some(
            player
                .map(|player| service.player_skills(player).total_xp.to_string())
                .unwrap_or_else(|| "0".to_owned()),
        );
    }
    if params == "party_size" {
        return Some(
            player
                .map(|player| service.party_members(player).len().to_string())
                .unwrap_or_else(|| "0".to_owned()),
        );
    }
    if let Some(rest) = params.strip_prefix("level_") {
        let skill = skill_from_param(rest)?;
        let level = player
            .map(|player| service.player_skills(player).skills[&skill].level)
            .unwrap_or(1);
        return Some(level.to_string());
    }
    if let Some(rest) = params.strip_prefix("xp_") {
        let skill = skill_from_param(rest)?;
        let xp = player
            .map(|player| service.skill_xp(player, skill))
            .unwrap_or(0);
        return Some(xp.to_string());
    }
    if let Some(rest) = params.strip_prefix("top_")
        && let Some((scope, field)) = rest.rsplit_once('_')
    {
        let skill = if scope == "overall" {
            None
        } else {
            Some(skill_from_param(scope)?)
        };
        let top = service.leaderboard(skill, 1);
        return match field {
            "player" => Some(
                top.first()
                    .map(|(player, _, _)| player.to_string())
                    .unwrap_or_default(),
            ),
            "xp" => Some(
                top.first()
                    .map(|(_, xp, _)| xp.to_string())
                    .unwrap_or_else(|| "0".to_owned()),
            ),
            "level" => Some(
                top.first()
                    .map(|(_, _, level)| level.to_string())
                    .unwrap_or_else(|| "0".to_owned()),
            ),
            _ => None,
        };
    }
    if let Some(rest) = params.strip_prefix("ability_")
        && let Some((key, field)) = rest.rsplit_once('_')
    {
        let ability = key.parse::<ActiveAbility>().ok()?;
        let now = service.current_time_ms();
        let player = player?;
        return match field {
            "active" => Some(
                if service.is_ability_active(player, ability, now) {
                    "yes"
                } else {
                    "no"
                }
                .to_owned(),
            ),
            "cooldown" => Some(
                service
                    .ability_cooldown_remaining(player, ability, now)
                    .to_string(),
            ),
            _ => None,
        };
    }
    None
}

/// PAPI expansion adapter for [`resolve_skills_placeholder`].
pub struct SkillsExpansion {
    service: Arc<SkillsService>,
}

impl SkillsExpansion {
    #[must_use]
    pub fn new(service: Arc<SkillsService>) -> Self {
        Self { service }
    }
}

impl Expansion for SkillsExpansion {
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
        resolve_skills_placeholder(&self.service, player, params)
    }
}

/// Registers the expansion into an already-created PAPI service.
pub fn register_papi_expansion(
    papi: &PapiService,
    service: Arc<SkillsService>,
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
        Arc::new(SkillsExpansion::new(service)),
        ExpansionType::External,
        &context,
        &mut config,
    )
}

/// Registers the expansion when `sunrise-papi` is present in the host.
pub fn install_papi_expansion(server: &mut dyn ServerContext, service: Arc<SkillsService>) -> bool {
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
    use std::sync::atomic::{AtomicU64, Ordering};

    use sunrise_papi::{PlayerSnapshot, ServerSnapshot};

    use super::*;

    #[test]
    fn expansion_registers_and_resolves_skill_placeholders() {
        let now = Arc::new(AtomicU64::new(1_000));
        let clock_now = Arc::clone(&now);
        let service = Arc::new(SkillsService::with_clock(Arc::new(move || {
            clock_now.load(Ordering::SeqCst)
        })));
        let player = PlayerId::new(7);
        service.grant_xp(player, Skill::Mining, 10_000).unwrap();
        service.grant_xp(player, Skill::Combat, 5_000).unwrap();
        service.create_party(player).unwrap();
        service
            .activate_ability(player, ActiveAbility::SuperBreaker, 1_000)
            .unwrap();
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
                "%skills_level_mining%"
            ),
            service.player_skills(player).skills[&Skill::Mining]
                .level
                .to_string()
        );
        assert_eq!(
            papi.resolve(
                &ServerSnapshot::default(),
                Some(&snapshot),
                "%skills_xp_mining%"
            ),
            "10000"
        );
        assert_eq!(
            papi.resolve(
                &ServerSnapshot::default(),
                Some(&snapshot),
                "%skills_total_xp%"
            ),
            "15000"
        );
        assert_eq!(
            papi.resolve(
                &ServerSnapshot::default(),
                Some(&snapshot),
                "%skills_party_size%"
            ),
            "1"
        );
        assert_eq!(
            papi.resolve(
                &ServerSnapshot::default(),
                Some(&snapshot),
                "%skills_ability_super_breaker_active%"
            ),
            "yes"
        );
        assert_eq!(
            papi.resolve(
                &ServerSnapshot::default(),
                Some(&snapshot),
                "%skills_top_mining_player%"
            ),
            player.to_string()
        );
        assert_eq!(
            resolve_skills_placeholder(&service, None, "total_level"),
            Some("0".to_owned())
        );
        assert!(papi.registry().unregister(EXPANSION_IDENTIFIER));
    }
}
