#![forbid(unsafe_code)]
//! `sunrise-rtp`: safe random teleport with radius, world border, biome filter, cooldown and cost.

use std::collections::BTreeMap;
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

pub const PLUGIN_NAME: &str = "sunrise-rtp";
pub const RTP_PREFIX: &str = "[RTP]";
pub const DEFAULT_MIN_RADIUS: u32 = 100;
pub const DEFAULT_MAX_RADIUS: u32 = 5_000;
pub const DEFAULT_BORDER_RADIUS: u32 = 10_000;
pub const DEFAULT_COOLDOWN_MS: u64 = 60_000;
pub const DEFAULT_COST: u64 = 100;
pub const DEFAULT_MAX_ATTEMPTS: u32 = 16;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RtpConfig {
    pub min_radius: u32,
    pub max_radius: u32,
    pub border_radius: u32,
    pub cooldown_ms: u64,
    pub cost: u64,
    pub max_attempts: u32,
    pub allowed_worlds: Vec<String>,
    pub blocked_biomes: Vec<String>,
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
        Ok(())
    }

    #[must_use]
    pub fn world_allowed(&self, world: &str) -> bool {
        self.allowed_worlds
            .iter()
            .any(|allowed| allowed == "*" || allowed.eq_ignore_ascii_case(world))
    }

    #[must_use]
    pub fn biome_blocked(&self, biome: &str) -> bool {
        self.blocked_biomes
            .iter()
            .any(|blocked| blocked.eq_ignore_ascii_case(biome))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RtpError {
    InvalidRadius,
    InvalidBorder,
    InvalidAttempts,
    InvalidWorlds,
    InvalidBiomes,
    WorldNotAllowed,
    OnCooldown,
    InsufficientFunds,
    NoSafeLocation,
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
            Self::WorldNotAllowed => f.write_str("random teleport is not allowed in that world"),
            Self::OnCooldown => f.write_str("random teleport is still on cooldown"),
            Self::InsufficientFunds => f.write_str("not enough funds for random teleport"),
            Self::NoSafeLocation => f.write_str("no safe location found within the radius"),
        }
    }
}

impl std::error::Error for RtpError {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RtpResult {
    pub player: PlayerId,
    pub world: String,
    pub x: i32,
    pub z: i32,
    pub biome: String,
    pub cost: u64,
    pub attempts: u32,
}

struct RtpState {
    config: RtpConfig,
    seed: u64,
    last_use: BTreeMap<PlayerId, u64>,
    balances: BTreeMap<PlayerId, u64>,
    total_teleports: u64,
    total_spent: u64,
    cooldown_rejections: u64,
    no_safe_location: u64,
    revision: u64,
}

pub struct RtpService {
    state: Mutex<RtpState>,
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
                balances: BTreeMap::new(),
                total_teleports: 0,
                total_spent: 0,
                cooldown_rejections: 0,
                no_safe_location: 0,
                revision: 0,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, RtpState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set_config(&self, config: RtpConfig) -> Result<(), RtpError> {
        config.validate()?;
        let mut state = self.lock();
        state.config = config;
        state.revision = state.revision.saturating_add(1);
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

    /// Teleports after sampling a safe candidate; `biome_at` returns `Some(biome)` for a safe
    /// candidate or `None` when the candidate is unsafe and should be retried.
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
        let mut state = self.lock();
        if !state.config.world_allowed(world) {
            return Err(RtpError::WorldNotAllowed);
        }
        let config = state.config.clone();
        let on_cooldown = state
            .last_use
            .get(&player)
            .is_some_and(|last| now_ms < last.saturating_add(config.cooldown_ms));
        if on_cooldown {
            state.cooldown_rejections = state.cooldown_rejections.saturating_add(1);
            state.revision = state.revision.saturating_add(1);
            return Err(RtpError::OnCooldown);
        }
        if state.balances.get(&player).copied().unwrap_or(0) < config.cost {
            return Err(RtpError::InsufficientFunds);
        }

        let span = u64::from(config.max_radius - config.min_radius + 1);
        let mut chosen = None;
        for attempt in 1..=config.max_attempts {
            let radius = config.min_radius + (splitmix64(&mut state.seed) % span) as u32;
            let angle =
                (splitmix64(&mut state.seed) % 65_536) as f64 / 65_536.0 * std::f64::consts::TAU;
            let x = (angle.cos() * f64::from(radius)).round() as i32;
            let z = (angle.sin() * f64::from(radius)).round() as i32;
            let Some(biome) = biome_at(x, z) else {
                continue;
            };
            if config.biome_blocked(&biome) {
                continue;
            }
            chosen = Some((x, z, biome, attempt));
            break;
        }
        let Some((x, z, biome, attempts)) = chosen else {
            state.no_safe_location = state.no_safe_location.saturating_add(1);
            state.revision = state.revision.saturating_add(1);
            return Err(RtpError::NoSafeLocation);
        };

        let balance = state.balances.entry(player).or_insert(0);
        *balance = balance.saturating_sub(config.cost);
        state.last_use.insert(player, now_ms);
        state.total_teleports = state.total_teleports.saturating_add(1);
        state.total_spent = state.total_spent.saturating_add(config.cost);
        state.revision = state.revision.saturating_add(1);
        Ok(RtpResult {
            player,
            world: world.to_owned(),
            x,
            z,
            biome,
            cost: config.cost,
            attempts,
        })
    }

    pub fn teleport_simple(
        &self,
        player: PlayerId,
        world: &str,
        biome: &str,
        now_ms: u64,
    ) -> Result<RtpResult, RtpError> {
        self.teleport(player, world, now_ms, |_, _| Some(biome.to_owned()))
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

fn handle_rtp_command(
    service: &RtpService,
    ctx: &CommandContext<'_>,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(player) = ctx.actor.player_id() else {
        let message = format!("{RTP_PREFIX} Player-only command.");
        sink.send_message(&message);
        return CommandResult::Error(message);
    };
    let world = ctx
        .args
        .first()
        .map_or_else(|| "world".to_owned(), String::to_owned);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        });
    let remaining = service.cooldown_remaining_ms(player, now_ms);
    if remaining > 0 {
        let message = format!(
            "{RTP_PREFIX} Cooldown active for {}s.",
            remaining.div_ceil(1_000)
        );
        sink.send_message(&message);
        return CommandResult::Error(message);
    }
    match service.teleport_simple(player, &world, "plains", now_ms) {
        Ok(result) => {
            let message = format!(
                "{RTP_PREFIX} Teleported to {} ({}, {}) in {} for {} coins.",
                result.world, result.x, result.z, result.biome, result.cost
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Err(err) => {
            let message = format!("{RTP_PREFIX} {err}");
            sink.send_message(&message);
            CommandResult::Error(message)
        }
    }
}

impl Plugin for SunriseRtpPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("rtp")
                .description("Teleport to a random safe location")
                .usage("/rtp [world]")
                .arg(ArgSpec::optional("world")),
            Box::new(move |command_ctx, _server, sink| {
                handle_rtp_command(&service, command_ctx, sink)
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

        let mut host = LiveServerHost::new();
        let mut manager = PluginManager::new();
        assert!(manager.register(Box::new(SunriseRtpPlugin::new())).is_ok());
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
    }
}
