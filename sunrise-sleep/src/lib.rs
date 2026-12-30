#![forbid(unsafe_code)]
//! `sunrise-sleep`: configurable night-skip percentage with world filtering, AFK exclusion and broadcasts.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::Serialize;
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::error::SdkResult;
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext};

pub const PLUGIN_NAME: &str = "sunrise-sleep";
pub const SLEEP_PREFIX: &str = "[Sleep]";
pub const DEFAULT_PERCENTAGE: u8 = 50;
pub const MAX_MESSAGE_LEN: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SleepConfig {
    pub percentage: u8,
    pub allowed_worlds: Vec<String>,
    pub afk_excluded: bool,
    pub broadcast_message: String,
}

impl Default for SleepConfig {
    fn default() -> Self {
        Self {
            percentage: DEFAULT_PERCENTAGE,
            allowed_worlds: vec!["*".to_owned()],
            afk_excluded: true,
            broadcast_message:
                "{sleeping}/{eligible} players are sleeping in {world}; skipping the night."
                    .to_owned(),
        }
    }
}

impl SleepConfig {
    pub fn validate(&self) -> Result<(), SleepError> {
        if self.percentage == 0 || self.percentage > 100 {
            return Err(SleepError::InvalidPercentage);
        }
        if self.allowed_worlds.is_empty()
            || self.allowed_worlds.iter().any(|world| !valid_world(world))
        {
            return Err(SleepError::InvalidWorlds);
        }
        if self.broadcast_message.trim().is_empty()
            || self.broadcast_message.len() > MAX_MESSAGE_LEN
            || self.broadcast_message.chars().any(char::is_control)
        {
            return Err(SleepError::InvalidMessage);
        }
        Ok(())
    }

    #[must_use]
    pub fn world_allowed(&self, world: &str) -> bool {
        self.allowed_worlds
            .iter()
            .any(|allowed| allowed == "*" || allowed.eq_ignore_ascii_case(world))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SleepError {
    InvalidPercentage,
    InvalidWorlds,
    InvalidMessage,
    InvalidWorld,
}

impl fmt::Display for SleepError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPercentage => f.write_str("sleep percentage must be between 1 and 100"),
            Self::InvalidWorlds => f.write_str("at least one valid allowed world is required"),
            Self::InvalidMessage => {
                f.write_str("broadcast message must be 1-256 single-line characters")
            }
            Self::InvalidWorld => f.write_str("world name must be 1-64 characters"),
        }
    }
}

impl std::error::Error for SleepError {}

fn valid_world(world: &str) -> bool {
    let trimmed = world.trim();
    !trimmed.is_empty() && trimmed.len() <= 64 && !trimmed.chars().any(char::is_control)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SleepEvaluation {
    pub world: String,
    pub allowed: bool,
    pub total_players: usize,
    pub eligible_players: usize,
    pub sleeping_players: usize,
    pub required_players: usize,
    pub skip_night: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SkipEvent {
    pub world: String,
    pub evaluation: SleepEvaluation,
    pub message: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SleepPlayer {
    sleeping: bool,
    afk: bool,
}

struct SleepState {
    config: SleepConfig,
    worlds: BTreeMap<String, BTreeMap<PlayerId, SleepPlayer>>,
    skipped_this_night: BTreeSet<String>,
    total_skips: u64,
    total_broadcasts: u64,
    revision: u64,
}

pub struct SleepService {
    state: Mutex<SleepState>,
}

fn format_broadcast(template: &str, evaluation: &SleepEvaluation) -> String {
    template
        .replace("{world}", &evaluation.world)
        .replace("{sleeping}", &evaluation.sleeping_players.to_string())
        .replace("{eligible}", &evaluation.eligible_players.to_string())
        .replace("{required}", &evaluation.required_players.to_string())
        .replace("{total}", &evaluation.total_players.to_string())
}

impl SleepService {
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(SleepConfig::default())
    }

    #[must_use]
    pub fn with_config(config: SleepConfig) -> Self {
        Self {
            state: Mutex::new(SleepState {
                config,
                worlds: BTreeMap::new(),
                skipped_this_night: BTreeSet::new(),
                total_skips: 0,
                total_broadcasts: 0,
                revision: 0,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, SleepState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn configure(&self, config: SleepConfig) -> Result<(), SleepError> {
        config.validate()?;
        let mut state = self.lock();
        state.config = config;
        state.revision = state.revision.saturating_add(1);
        Ok(())
    }

    #[must_use]
    pub fn config(&self) -> SleepConfig {
        self.lock().config.clone()
    }

    pub fn update_player(
        &self,
        world: &str,
        player: PlayerId,
        sleeping: bool,
        afk: bool,
    ) -> Result<(), SleepError> {
        if !valid_world(world) {
            return Err(SleepError::InvalidWorld);
        }
        let mut state = self.lock();
        state
            .worlds
            .entry(world.trim().to_owned())
            .or_default()
            .insert(player, SleepPlayer { sleeping, afk });
        state.revision = state.revision.saturating_add(1);
        Ok(())
    }

    pub fn remove_player(&self, world: &str, player: PlayerId) -> bool {
        let mut state = self.lock();
        let removed = state
            .worlds
            .get_mut(world)
            .is_some_and(|players| players.remove(&player).is_some());
        if state.worlds.get(world).is_some_and(BTreeMap::is_empty) {
            state.worlds.remove(world);
            state.skipped_this_night.remove(world);
        }
        if removed {
            state.revision = state.revision.saturating_add(1);
        }
        removed
    }

    fn evaluate_locked(state: &SleepState, world: &str) -> SleepEvaluation {
        let allowed = state.config.world_allowed(world);
        let players = state.worlds.get(world);
        let total_players = players.map_or(0, BTreeMap::len);
        let eligible: Vec<&SleepPlayer> = players
            .map(|map| {
                map.values()
                    .filter(|player| !(state.config.afk_excluded && player.afk))
                    .collect()
            })
            .unwrap_or_default();
        let eligible_players = eligible.len();
        let sleeping_players = eligible.iter().filter(|player| player.sleeping).count();
        let required_players = if !allowed || eligible_players == 0 {
            0
        } else {
            (eligible_players * usize::from(state.config.percentage))
                .div_ceil(100)
                .max(1)
        };
        SleepEvaluation {
            world: world.to_owned(),
            allowed,
            total_players,
            eligible_players,
            sleeping_players,
            required_players,
            skip_night: allowed && required_players > 0 && sleeping_players >= required_players,
        }
    }

    #[must_use]
    pub fn evaluate(&self, world: &str) -> SleepEvaluation {
        let state = self.lock();
        Self::evaluate_locked(&state, world)
    }

    /// Returns a broadcast once per night when the configured sleep threshold is met.
    pub fn try_skip(&self, world: &str) -> Option<SkipEvent> {
        let mut state = self.lock();
        let evaluation = Self::evaluate_locked(&state, world);
        if !evaluation.skip_night || state.skipped_this_night.contains(world) {
            return None;
        }
        let message = format_broadcast(&state.config.broadcast_message, &evaluation);
        if !state.skipped_this_night.insert(world.to_owned()) {
            return None;
        }
        state.total_skips = state.total_skips.saturating_add(1);
        state.total_broadcasts = state.total_broadcasts.saturating_add(1);
        if let Some(players) = state.worlds.get_mut(world) {
            for player in players.values_mut() {
                player.sleeping = false;
            }
        }
        state.revision = state.revision.saturating_add(1);
        Some(SkipEvent {
            world: world.to_owned(),
            evaluation,
            message,
        })
    }

    /// Resets the per-night guard and sleeping flags so the next night can skip again.
    pub fn start_night(&self, world: &str) {
        let mut state = self.lock();
        state.skipped_this_night.remove(world);
        if let Some(players) = state.worlds.get_mut(world) {
            for player in players.values_mut() {
                player.sleeping = false;
            }
        }
        state.revision = state.revision.saturating_add(1);
    }

    #[must_use]
    pub fn panel_snapshot(&self) -> SleepPanelSnapshot {
        let state = self.lock();
        let sleeping_now: usize = state
            .worlds
            .values()
            .flat_map(BTreeMap::values)
            .filter(|player| player.sleeping)
            .count();
        SleepPanelSnapshot {
            plugin: PLUGIN_NAME.to_owned(),
            percentage: state.config.percentage,
            afk_excluded: state.config.afk_excluded,
            allowed_worlds: state.config.allowed_worlds.clone(),
            worlds_tracked: state.worlds.len(),
            sleeping_now,
            worlds_skipped: state.skipped_this_night.len(),
            total_skips: state.total_skips,
            total_broadcasts: state.total_broadcasts,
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
            format!("percentage: {}%", snapshot.percentage),
            format!("allowed_worlds: {}", snapshot.allowed_worlds.join(", ")),
            format!("afk_excluded: {}", snapshot.afk_excluded),
        ];
        PanelDescriptor::new(PLUGIN_NAME, Component::text("Sunrise Sleep"))
            .with_revision(snapshot.revision)
            .with_widgets(vec![
                PanelWidget::metric("percentage", f64::from(snapshot.percentage)),
                PanelWidget::metric("worlds_tracked", snapshot.worlds_tracked as f64),
                PanelWidget::metric("total_skips", snapshot.total_skips as f64),
                PanelWidget::metric("total_broadcasts", snapshot.total_broadcasts as f64),
                PanelWidget::log(lines),
            ])
    }
}

impl Default for SleepService {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SleepPanelSnapshot {
    pub plugin: String,
    pub percentage: u8,
    pub afk_excluded: bool,
    pub allowed_worlds: Vec<String>,
    pub worlds_tracked: usize,
    pub sleeping_now: usize,
    pub worlds_skipped: usize,
    pub total_skips: u64,
    pub total_broadcasts: u64,
    pub revision: u64,
}

pub fn plugin_meta() -> PluginMeta {
    PluginMeta::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION")).with_api_version(ApiVersion::new(8, 0))
}

pub struct SunriseSleepPlugin {
    meta: PluginMeta,
    service: Arc<SleepService>,
}

impl SunriseSleepPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self::with_service(Arc::new(SleepService::new()))
    }

    #[must_use]
    pub fn with_service(service: Arc<SleepService>) -> Self {
        Self {
            meta: plugin_meta(),
            service,
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<SleepService> {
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

impl Default for SunriseSleepPlugin {
    fn default() -> Self {
        Self::new()
    }
}

fn handle_sleep_command(
    service: &SleepService,
    ctx: &CommandContext<'_>,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(player) = ctx.actor.player_id() else {
        let message = format!("{SLEEP_PREFIX} Player-only command.");
        sink.send_message(&message);
        return CommandResult::Error(message);
    };
    let subcommand = ctx.args.first().map(String::as_str);
    let world = ctx
        .args
        .get(1)
        .map_or_else(|| "world".to_owned(), String::to_owned);
    match subcommand {
        None | Some("sleep") => {
            if let Err(err) = service.update_player(&world, player, true, false) {
                let message = format!("{SLEEP_PREFIX} {err}");
                sink.send_message(&message);
                return CommandResult::Error(message);
            }
            if let Some(event) = service.try_skip(&world) {
                sink.send_message(&event.message);
                let message = format!(
                    "{SLEEP_PREFIX} Night skipped in {} ({}/{} sleeping).",
                    event.evaluation.world,
                    event.evaluation.sleeping_players,
                    event.evaluation.eligible_players
                );
                sink.send_message(&message);
                return CommandResult::Ok(Some(message));
            }
            let evaluation = service.evaluate(&world);
            let message = format!(
                "{SLEEP_PREFIX} Sleeping in {}: {}/{} required players.",
                evaluation.world, evaluation.sleeping_players, evaluation.required_players
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some("wake") => {
            if let Err(err) = service.update_player(&world, player, false, false) {
                let message = format!("{SLEEP_PREFIX} {err}");
                sink.send_message(&message);
                return CommandResult::Error(message);
            }
            let message = format!("{SLEEP_PREFIX} You are no longer sleeping.");
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some("afk") => {
            if let Err(err) = service.update_player(&world, player, false, true) {
                let message = format!("{SLEEP_PREFIX} {err}");
                sink.send_message(&message);
                return CommandResult::Error(message);
            }
            let message = format!("{SLEEP_PREFIX} Marked AFK; excluded from sleep counts.");
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some("status") => {
            let evaluation = service.evaluate(&world);
            let message = format!(
                "{SLEEP_PREFIX} {} ({}/{} eligible sleeping, {} required, allowed: {}).",
                evaluation.world,
                evaluation.sleeping_players,
                evaluation.eligible_players,
                evaluation.required_players,
                evaluation.allowed
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some(other) => {
            let message = format!("{SLEEP_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&message);
            CommandResult::Usage(message)
        }
    }
}

impl Plugin for SunriseSleepPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("sleep")
                .description("Sleep to skip the night and check sleep status")
                .usage("/sleep <sleep|wake|afk|status> [world]")
                .subcommand(CommandSpec::new("sleep").arg(ArgSpec::optional("world")))
                .subcommand(CommandSpec::new("wake").arg(ArgSpec::optional("world")))
                .subcommand(CommandSpec::new("afk").arg(ArgSpec::optional("world")))
                .subcommand(CommandSpec::new("status").arg(ArgSpec::optional("world"))),
            Box::new(move |command_ctx, _server, sink| {
                handle_sleep_command(&service, command_ctx, sink)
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

    #[test]
    fn config_validation_and_world_filtering() {
        let service = SleepService::new();
        let config = SleepConfig {
            percentage: 0,
            ..SleepConfig::default()
        };
        assert_eq!(
            service.configure(config),
            Err(SleepError::InvalidPercentage)
        );
        let config = SleepConfig {
            allowed_worlds: vec![],
            ..SleepConfig::default()
        };
        assert_eq!(service.configure(config), Err(SleepError::InvalidWorlds));
        let config = SleepConfig {
            broadcast_message: "  ".to_owned(),
            ..SleepConfig::default()
        };
        assert_eq!(service.configure(config), Err(SleepError::InvalidMessage));

        let config = SleepConfig {
            percentage: 50,
            allowed_worlds: vec!["world".to_owned()],
            afk_excluded: true,
            broadcast_message: "night skipped in {world}".to_owned(),
        };
        ok(service.configure(config));
        ok(service.update_player("world", player(1), true, false));
        ok(service.update_player("world_nether", player(1), true, false));
        let world_eval = service.evaluate("world");
        assert!(world_eval.allowed);
        assert!(world_eval.skip_night);
        let nether_eval = service.evaluate("world_nether");
        assert!(!nether_eval.allowed);
        assert!(!nether_eval.skip_night);
        assert_eq!(service.try_skip("world_nether"), None);
    }

    #[test]
    fn percentage_threshold_and_afk_exclusion() {
        let config = SleepConfig {
            percentage: 60,
            allowed_worlds: vec!["world".to_owned()],
            afk_excluded: true,
            broadcast_message: "{sleeping}/{eligible} in {world} (need {required})".to_owned(),
        };
        let service = SleepService::with_config(config);
        for id in 1..=5 {
            ok(service.update_player("world", player(id), false, false));
        }
        assert_eq!(service.evaluate("world").required_players, 3);
        ok(service.update_player("world", player(1), true, false));
        ok(service.update_player("world", player(2), true, false));
        assert!(!service.evaluate("world").skip_night);
        ok(service.update_player("world", player(3), false, true));
        let evaluation = service.evaluate("world");
        assert_eq!(evaluation.total_players, 5);
        assert_eq!(evaluation.eligible_players, 4);
        assert_eq!(evaluation.required_players, 3);
        ok(service.update_player("world", player(4), true, false));
        let evaluation = service.evaluate("world");
        assert_eq!(evaluation.sleeping_players, 3);
        assert!(evaluation.skip_night);

        let event = match service.try_skip("world") {
            Some(event) => event,
            None => panic!("expected skip event"),
        };
        assert_eq!(event.message, "3/4 in world (need 3)");
        assert_eq!(service.evaluate("world").sleeping_players, 0);
        assert_eq!(service.try_skip("world"), None);
        assert_eq!(service.panel_snapshot().total_skips, 1);
        assert_eq!(service.panel_snapshot().total_broadcasts, 1);

        service.start_night("world");
        ok(service.update_player("world", player(1), true, false));
        ok(service.update_player("world", player(2), true, false));
        ok(service.update_player("world", player(4), true, false));
        assert!(service.try_skip("world").is_some());
        assert_eq!(service.panel_snapshot().total_skips, 2);

        let config = SleepConfig {
            afk_excluded: false,
            ..service.config()
        };
        ok(service.configure(config));
        for id in 1..=5 {
            ok(service.update_player("world", player(id), id <= 3, id == 5));
        }
        let evaluation = service.evaluate("world");
        assert_eq!(evaluation.eligible_players, 5);
        assert_eq!(evaluation.sleeping_players, 3);
        assert_eq!(evaluation.required_players, 3);
        assert!(evaluation.skip_night);
    }

    #[test]
    fn no_skip_when_all_eligible_afk_and_remove_player() {
        let service = SleepService::new();
        ok(service.update_player("world", player(1), false, true));
        let evaluation = service.evaluate("world");
        assert_eq!(evaluation.eligible_players, 0);
        assert_eq!(evaluation.required_players, 0);
        assert!(!evaluation.skip_night);
        assert_eq!(service.try_skip("world"), None);
        assert!(service.remove_player("world", player(1)));
        assert!(!service.remove_player("world", player(1)));
        assert_eq!(service.panel_snapshot().worlds_tracked, 0);
    }

    #[test]
    fn snapshot_and_lifecycle() {
        let service = SleepService::new();
        service.start_night("world");
        ok(service.update_player("world", player(1), true, false));
        assert!(service.try_skip("world").is_some());
        let snapshot = service.panel_snapshot();
        assert_eq!(snapshot.plugin, PLUGIN_NAME);
        assert_eq!(snapshot.total_skips, 1);
        assert_eq!(snapshot.total_broadcasts, 1);
        let value: serde_json::Value = ok(serde_json::from_str(&service.panel_snapshot_json()));
        assert_eq!(value["plugin"], PLUGIN_NAME);
        assert_eq!(value["total_skips"], 1);
        let _ = format!("{:?}", service.panel_descriptor());

        let mut host = LiveServerHost::new();
        let mut manager = PluginManager::new();
        assert!(
            manager
                .register(Box::new(SunriseSleepPlugin::new()))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
    }
}
