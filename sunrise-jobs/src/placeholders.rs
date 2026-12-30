//! PlaceholderAPI expansion exposing job state as `%jobs_*%`.

use std::collections::BTreeSet;
use std::sync::{Arc, LazyLock};

use sunrise_papi::sdk_plugin::PapiService;
use sunrise_papi::{Expansion, ExpansionType, PapiConfig, PlaceholderContext, RegistrationContext};
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::prelude::ServerContext;

use crate::{Job, JobsService, PLUGIN_NAME, payout_for, system_clock_millis};

pub const EXPANSION_IDENTIFIER: &str = "jobs";

static PLACEHOLDERS: LazyLock<Vec<String>> = LazyLock::new(|| {
    let mut keys: Vec<String> = [
        "total_level",
        "jobs_count",
        "max_jobs",
        "top_player",
        "top_xp",
        "booster_global_xp",
        "booster_global_money",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    for job in Job::ALL {
        let key = job.name().to_ascii_lowercase();
        keys.push(format!("job_{key}_level"));
        keys.push(format!("job_{key}_xp"));
        keys.push(format!("job_{key}_payout"));
        keys.push(format!("top_{key}_player"));
        keys.push(format!("top_{key}_xp"));
        keys.push(format!("top_{key}_level"));
        keys.push(format!("booster_{key}_xp"));
        keys.push(format!("booster_{key}_money"));
    }
    keys
});

fn job_from_param(raw: &str) -> Option<Job> {
    raw.parse::<Job>().ok()
}

/// Resolves a `%jobs_<params>%` placeholder against the live service.
#[must_use]
pub fn resolve_jobs_placeholder(
    service: &JobsService,
    player: Option<PlayerId>,
    params: &str,
) -> Option<String> {
    let params = params.trim().to_ascii_lowercase();
    let now = system_clock_millis();
    match params.as_str() {
        "total_level" => {
            return Some(
                player
                    .map(|player| {
                        service
                            .employment(player)
                            .iter()
                            .map(|entry| entry.level)
                            .sum::<u32>()
                            .to_string()
                    })
                    .unwrap_or_else(|| "0".to_owned()),
            );
        }
        "jobs_count" => {
            return Some(
                player
                    .map(|player| service.employment(player).len().to_string())
                    .unwrap_or_else(|| "0".to_owned()),
            );
        }
        "max_jobs" => return Some(service.config().max_jobs_per_player.to_string()),
        "booster_global_xp" => {
            return Some(
                service
                    .global_booster(now)
                    .map(|b| b.xp_percent.to_string())
                    .unwrap_or_else(|| "0".to_owned()),
            );
        }
        "booster_global_money" => {
            return Some(
                service
                    .global_booster(now)
                    .map(|b| b.money_percent.to_string())
                    .unwrap_or_else(|| "0".to_owned()),
            );
        }
        "top_player" | "top_xp" => {
            let top = service.leaderboard(None, 1);
            return Some(if params == "top_player" {
                top.first()
                    .map(|(player, _, _)| player.to_string())
                    .unwrap_or_default()
            } else {
                top.first()
                    .map(|(_, xp, _)| xp.to_string())
                    .unwrap_or_else(|| "0".to_owned())
            });
        }
        _ => {}
    }
    if let Some(rest) = params.strip_prefix("job_")
        && let Some((job_key, field)) = rest.rsplit_once('_')
    {
        let job = job_from_param(job_key)?;
        let player = player?;
        let entry = service
            .employment(player)
            .into_iter()
            .find(|entry| entry.job == job);
        return match field {
            "level" => Some(entry.map(|e| e.level).unwrap_or(1).to_string()),
            "xp" => Some(entry.map(|e| e.xp).unwrap_or(0).to_string()),
            "payout" => {
                let level = entry.map(|e| e.level).unwrap_or(1);
                Some(payout_for(job, level).to_string())
            }
            _ => None,
        };
    }
    if let Some(rest) = params.strip_prefix("top_")
        && let Some((job_key, field)) = rest.rsplit_once('_')
    {
        let job = job_from_param(job_key)?;
        let top = service.leaderboard(Some(job), 1);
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
    if let Some(rest) = params.strip_prefix("booster_")
        && let Some((job_key, field)) = rest.rsplit_once('_')
    {
        let job = job_from_param(job_key)?;
        let booster = service.job_booster(job, now);
        return match field {
            "xp" => Some(
                booster
                    .map(|b| b.xp_percent.to_string())
                    .unwrap_or_else(|| "0".to_owned()),
            ),
            "money" => Some(
                booster
                    .map(|b| b.money_percent.to_string())
                    .unwrap_or_else(|| "0".to_owned()),
            ),
            _ => None,
        };
    }
    None
}

/// PAPI expansion adapter for [`resolve_jobs_placeholder`].
pub struct JobsExpansion {
    service: Arc<JobsService>,
}

impl JobsExpansion {
    #[must_use]
    pub fn new(service: Arc<JobsService>) -> Self {
        Self { service }
    }
}

impl Expansion for JobsExpansion {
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
        resolve_jobs_placeholder(&self.service, player, params)
    }
}

/// Registers the expansion into an already-created PAPI service.
pub fn register_papi_expansion(
    papi: &PapiService,
    service: Arc<JobsService>,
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
        Arc::new(JobsExpansion::new(service)),
        ExpansionType::External,
        &context,
        &mut config,
    )
}

/// Registers the expansion when `sunrise-papi` is present in the host.
pub fn install_papi_expansion(server: &mut dyn ServerContext, service: Arc<JobsService>) -> bool {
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
    fn expansion_registers_and_resolves_job_placeholders() {
        let service = Arc::new(JobsService::new());
        let player = PlayerId::new(7);
        service.join(player, Job::Miner).unwrap();
        service.perform_action(player, Job::Miner, 1_000).unwrap();
        service.set_global_booster(50, 25, 0, 0).unwrap();
        service.set_job_booster(Job::Miner, 10, 5, 0, 0).unwrap();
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
                "%jobs_job_miner_xp%"
            ),
            "4"
        );
        assert_eq!(
            papi.resolve(
                &ServerSnapshot::default(),
                Some(&snapshot),
                "%jobs_jobs_count%"
            ),
            "1"
        );
        assert_eq!(
            papi.resolve(
                &ServerSnapshot::default(),
                Some(&snapshot),
                "%jobs_max_jobs%"
            ),
            "3"
        );
        assert_eq!(
            papi.resolve(
                &ServerSnapshot::default(),
                Some(&snapshot),
                "%jobs_top_miner_player%"
            ),
            player.to_string()
        );
        assert_eq!(
            papi.resolve(
                &ServerSnapshot::default(),
                Some(&snapshot),
                "%jobs_booster_global_xp%"
            ),
            "50"
        );
        assert!(papi.registry().unregister(EXPANSION_IDENTIFIER));
    }
}
