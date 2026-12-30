#![forbid(unsafe_code)]
//! `sunrise-discord`: bidirectional Discord bridge with alerts, staff console and link codes.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::command::{CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::error::{SdkError, SdkResult};
use sunrise_plugin_sdk::event::EventPriority;
use sunrise_plugin_sdk::events::player::{PlayerDeathEvent, PlayerJoinEvent, PlayerQuitEvent};
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext};

pub const PLUGIN_NAME: &str = "sunrise-discord";
pub const COMMAND_NAME: &str = "discord";
pub const SECRETS_FILE: &str = "discord-credentials.toml";
pub const LINK_CODE_TTL_MS: u64 = 10 * 60 * 1_000;
const MAX_SECRET_FILE_BYTES: u64 = 16 * 1024;
const MAX_OUTBOUND: usize = 64;

#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[must_use]
    pub fn expose_for_transport(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("\"[REDACTED]\"")
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct DiscordCredentials {
    token: SecretString,
    webhook_url: Option<SecretString>,
    guild_id: Option<String>,
    channel_id: Option<String>,
    staff_channel_id: Option<String>,
}

impl fmt::Debug for DiscordCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiscordCredentials")
            .field("token", &self.token)
            .field("webhook_url", &self.webhook_url)
            .field("guild_id", &self.guild_id)
            .field("channel_id", &self.channel_id)
            .field("staff_channel_id", &self.staff_channel_id)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialError {
    Missing,
    Unreadable,
    Symlink,
    NotRegularFile,
    BadPermissions(u32),
    TooLarge,
    Empty,
    InvalidFormat,
    InvalidToken,
    InvalidWebhook,
}

impl fmt::Display for CredentialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("credential file is missing"),
            Self::Unreadable => f.write_str("credential file is unreadable"),
            Self::Symlink => f.write_str("credential file must not be a symlink"),
            Self::NotRegularFile => f.write_str("credential file must be a regular file"),
            Self::BadPermissions(mode) => {
                write!(f, "credential file must have mode 0600, found {mode:04o}")
            }
            Self::TooLarge => f.write_str("credential file is too large"),
            Self::Empty => f.write_str("credential file is empty"),
            Self::InvalidFormat => f.write_str("credential file is not valid TOML"),
            Self::InvalidToken => f.write_str("discord token is invalid"),
            Self::InvalidWebhook => f.write_str("discord webhook URL is invalid"),
        }
    }
}

impl std::error::Error for CredentialError {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCredentials {
    token: String,
    #[serde(default)]
    webhook_url: Option<String>,
    #[serde(default)]
    guild_id: Option<String>,
    #[serde(default)]
    channel_id: Option<String>,
    #[serde(default)]
    staff_channel_id: Option<String>,
}

fn valid_secret_component(value: &str) -> bool {
    !value.is_empty() && !value.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn valid_webhook(value: &str) -> bool {
    valid_secret_component(value)
        && (value.starts_with("https://discord.com/api/webhooks/")
            || value.starts_with("https://discordapp.com/api/webhooks/"))
        && value.len() > "https://discord.com/api/webhooks/".len()
}

/// Loads Discord credentials from a fail-closed 0600 regular non-symlink file.
pub fn load_credentials(path: &Path) -> Result<DiscordCredentials, CredentialError> {
    let meta = fs::symlink_metadata(path).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => CredentialError::Missing,
        _ => CredentialError::Unreadable,
    })?;
    if meta.file_type().is_symlink() {
        return Err(CredentialError::Symlink);
    }
    if !meta.file_type().is_file() {
        return Err(CredentialError::NotRegularFile);
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode != 0o600 {
        return Err(CredentialError::BadPermissions(mode));
    }
    if meta.len() > MAX_SECRET_FILE_BYTES {
        return Err(CredentialError::TooLarge);
    }
    let mut file = fs::File::open(path).map_err(|_| CredentialError::Unreadable)?;
    let handle_meta = file.metadata().map_err(|_| CredentialError::Unreadable)?;
    if !handle_meta.is_file() {
        return Err(CredentialError::NotRegularFile);
    }
    if handle_meta.permissions().mode() & 0o777 != 0o600 {
        return Err(CredentialError::BadPermissions(
            handle_meta.permissions().mode() & 0o777,
        ));
    }
    let mut raw = String::new();
    file.by_ref()
        .take(MAX_SECRET_FILE_BYTES + 1)
        .read_to_string(&mut raw)
        .map_err(|_| CredentialError::InvalidFormat)?;
    if raw.trim().is_empty() {
        return Err(CredentialError::Empty);
    }
    let parsed: RawCredentials =
        toml::from_str(&raw).map_err(|_| CredentialError::InvalidFormat)?;
    let token = parsed.token.trim().to_owned();
    if token.is_empty() {
        return Err(CredentialError::Empty);
    }
    if !valid_secret_component(&token) {
        return Err(CredentialError::InvalidToken);
    }
    let webhook_url = match parsed.webhook_url {
        Some(url) => {
            let trimmed = url.trim().to_owned();
            if !valid_webhook(&trimmed) {
                return Err(CredentialError::InvalidWebhook);
            }
            Some(SecretString::new(trimmed))
        }
        None => None,
    };
    Ok(DiscordCredentials {
        token: SecretString::new(token),
        webhook_url,
        guild_id: parsed.guild_id.filter(|v| !v.trim().is_empty()),
        channel_id: parsed.channel_id.filter(|v| !v.trim().is_empty()),
        staff_channel_id: parsed.staff_channel_id.filter(|v| !v.trim().is_empty()),
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BridgeConfig {
    pub bridge_enabled: bool,
    pub join_alerts: bool,
    pub leave_alerts: bool,
    pub death_alerts: bool,
    pub advancement_alerts: bool,
    pub staff_console_enabled: bool,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            bridge_enabled: true,
            join_alerts: true,
            leave_alerts: true,
            death_alerts: true,
            advancement_alerts: true,
            staff_console_enabled: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DiscordStats {
    pub game_relays: u64,
    pub discord_relays: u64,
    pub alerts: u64,
    pub staff_commands: u64,
    pub link_codes_issued: u64,
    pub linked_accounts: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DiscordPanelSnapshot {
    pub plugin: String,
    pub bridge_configured: bool,
    pub token_configured: bool,
    pub webhook_configured: bool,
    pub bridge_enabled: bool,
    pub join_alerts: bool,
    pub leave_alerts: bool,
    pub death_alerts: bool,
    pub advancement_alerts: bool,
    pub staff_console_enabled: bool,
    pub game_relays: u64,
    pub discord_relays: u64,
    pub alerts: u64,
    pub staff_commands: u64,
    pub pending_link_codes: usize,
    pub linked_accounts: usize,
}

struct LinkCode {
    player: PlayerId,
    expires_at_ms: u64,
}

struct ServiceState {
    credentials: Option<DiscordCredentials>,
    config: BridgeConfig,
    link_codes: BTreeMap<String, LinkCode>,
    links: BTreeMap<PlayerId, String>,
    outbound: VecDeque<String>,
    stats: DiscordStats,
    revision: u64,
    code_counter: u64,
}

pub struct DiscordService {
    state: Mutex<ServiceState>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl DiscordService {
    #[must_use]
    pub fn new() -> Self {
        Self::with_clock(Arc::new(system_clock_millis))
    }

    #[must_use]
    pub fn with_clock(clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        Self {
            state: Mutex::new(ServiceState {
                credentials: None,
                config: BridgeConfig::default(),
                link_codes: BTreeMap::new(),
                links: BTreeMap::new(),
                outbound: VecDeque::new(),
                stats: DiscordStats::default(),
                revision: 0,
                code_counter: 0,
            }),
            clock,
        }
    }

    fn lock(&self) -> MutexGuard<'_, ServiceState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn now(&self) -> u64 {
        (self.clock)()
    }

    pub fn configure(&self, credentials: DiscordCredentials) {
        let mut state = self.lock();
        state.credentials = Some(credentials);
        state.revision = state.revision.saturating_add(1);
    }

    pub fn set_config(&self, config: BridgeConfig) {
        let mut state = self.lock();
        state.config = config;
        state.revision = state.revision.saturating_add(1);
    }

    #[must_use]
    pub fn config(&self) -> BridgeConfig {
        self.lock().config.clone()
    }

    #[must_use]
    pub fn is_configured(&self) -> bool {
        self.lock().credentials.is_some()
    }

    fn push_outbound(state: &mut ServiceState, line: String) {
        if state.outbound.len() >= MAX_OUTBOUND {
            state.outbound.pop_front();
        }
        state.outbound.push_back(line);
        state.revision = state.revision.saturating_add(1);
    }

    pub fn record_join(&self, _player: PlayerId, name: &str) {
        let mut state = self.lock();
        if state.credentials.is_none() || !state.config.bridge_enabled || !state.config.join_alerts
        {
            return;
        }
        state.stats.alerts = state.stats.alerts.saturating_add(1);
        let line = format!("[Discord] + {name} joined the server");
        Self::push_outbound(&mut state, line);
    }

    pub fn record_leave(&self, player: PlayerId, name: &str) {
        let _ = player;
        let mut state = self.lock();
        if state.credentials.is_none() || !state.config.bridge_enabled || !state.config.leave_alerts
        {
            return;
        }
        state.stats.alerts = state.stats.alerts.saturating_add(1);
        let line = format!("[Discord] - {name} left the server");
        Self::push_outbound(&mut state, line);
    }

    pub fn record_death(&self, player: PlayerId, name: &str) {
        let _ = player;
        let mut state = self.lock();
        if state.credentials.is_none() || !state.config.bridge_enabled || !state.config.death_alerts
        {
            return;
        }
        state.stats.alerts = state.stats.alerts.saturating_add(1);
        let line = format!("[Discord] ! {name} died");
        Self::push_outbound(&mut state, line);
    }

    pub fn record_advancement(&self, player: PlayerId, name: &str, advancement: &str) {
        let _ = player;
        let mut state = self.lock();
        if state.credentials.is_none()
            || !state.config.bridge_enabled
            || !state.config.advancement_alerts
        {
            return;
        }
        state.stats.alerts = state.stats.alerts.saturating_add(1);
        let line = format!("[Discord] * {name} made advancement: {advancement}");
        Self::push_outbound(&mut state, line);
    }

    pub fn relay_game_chat(&self, sender: &str, message: &str) -> Option<String> {
        let mut state = self.lock();
        if state.credentials.is_none() || !state.config.bridge_enabled {
            return None;
        }
        let line = format!("[{sender}] {message}");
        state.stats.game_relays = state.stats.game_relays.saturating_add(1);
        Self::push_outbound(&mut state, line.clone());
        Some(line)
    }

    pub fn relay_discord_chat(&self, discord_name: &str, message: &str) -> Option<String> {
        let mut state = self.lock();
        if state.credentials.is_none() || !state.config.bridge_enabled {
            return None;
        }
        state.stats.discord_relays = state.stats.discord_relays.saturating_add(1);
        state.revision = state.revision.saturating_add(1);
        Some(format!("[Discord] {discord_name}: {message}"))
    }

    pub fn record_staff_command(&self, actor: &str, command: &str) -> Option<String> {
        let mut state = self.lock();
        if state.credentials.is_none()
            || !state.config.bridge_enabled
            || !state.config.staff_console_enabled
        {
            return None;
        }
        state.stats.staff_commands = state.stats.staff_commands.saturating_add(1);
        let line = format!("[staff-console] {actor}: {command}");
        Self::push_outbound(&mut state, line.clone());
        Some(line)
    }

    pub fn begin_link(&self, player: PlayerId) -> String {
        let now = self.now();
        let mut state = self.lock();
        state.code_counter = state.code_counter.wrapping_add(1);
        let raw = player
            .to_string()
            .bytes()
            .fold(state.code_counter, |acc, byte| {
                acc.wrapping_mul(131).wrapping_add(u64::from(byte))
            });
        let code = format!("SUN-{:08X}", (raw ^ now) & 0xFFFF_FFFF);
        state.link_codes.insert(
            code.clone(),
            LinkCode {
                player,
                expires_at_ms: now.saturating_add(LINK_CODE_TTL_MS),
            },
        );
        state.stats.link_codes_issued = state.stats.link_codes_issued.saturating_add(1);
        state.revision = state.revision.saturating_add(1);
        code
    }

    pub fn complete_link(&self, code: &str, discord_id: &str) -> Result<PlayerId, String> {
        let trimmed_code = code.trim();
        let trimmed_id = discord_id.trim();
        if trimmed_code.is_empty() || trimmed_id.is_empty() || !valid_secret_component(trimmed_id) {
            return Err("Invalid link code or Discord ID.".to_owned());
        }
        let now = self.now();
        let mut state = self.lock();
        let Some(entry) = state.link_codes.remove(trimmed_code) else {
            return Err("Unknown or expired link code.".to_owned());
        };
        if entry.expires_at_ms <= now {
            return Err("Unknown or expired link code.".to_owned());
        }
        state.links.insert(entry.player, trimmed_id.to_owned());
        state.stats.linked_accounts = state.stats.linked_accounts.saturating_add(1);
        state.revision = state.revision.saturating_add(1);
        Ok(entry.player)
    }

    #[must_use]
    pub fn linked_discord_id(&self, player: PlayerId) -> Option<String> {
        self.lock().links.get(&player).cloned()
    }

    #[must_use]
    pub fn pending_outbound(&self) -> Vec<String> {
        self.lock().outbound.iter().cloned().collect()
    }

    #[must_use]
    pub fn stats(&self) -> DiscordStats {
        self.lock().stats.clone()
    }

    #[must_use]
    pub fn panel_snapshot(&self) -> DiscordPanelSnapshot {
        let state = self.lock();
        let configured = state.credentials.is_some();
        let webhook_configured = state
            .credentials
            .as_ref()
            .is_some_and(|creds| creds.webhook_url.is_some());
        DiscordPanelSnapshot {
            plugin: PLUGIN_NAME.to_owned(),
            bridge_configured: configured,
            token_configured: configured,
            webhook_configured,
            bridge_enabled: state.config.bridge_enabled,
            join_alerts: state.config.join_alerts,
            leave_alerts: state.config.leave_alerts,
            death_alerts: state.config.death_alerts,
            advancement_alerts: state.config.advancement_alerts,
            staff_console_enabled: state.config.staff_console_enabled,
            game_relays: state.stats.game_relays,
            discord_relays: state.stats.discord_relays,
            alerts: state.stats.alerts,
            staff_commands: state.stats.staff_commands,
            pending_link_codes: state.link_codes.len(),
            linked_accounts: state.links.len(),
        }
    }

    #[must_use]
    pub fn panel_snapshot_json(&self) -> String {
        serde_json::to_string(&self.panel_snapshot()).unwrap_or_else(|_| "{}".to_owned())
    }

    #[must_use]
    pub fn panel_descriptor(&self) -> PanelDescriptor {
        let snapshot = self.panel_snapshot();
        let state = self.lock();
        let lines = if state.outbound.is_empty() {
            vec!["no outbound bridge events yet".to_owned()]
        } else {
            state.outbound.iter().cloned().collect()
        };
        PanelDescriptor::new(PLUGIN_NAME, Component::text("Sunrise Discord"))
            .with_revision(state.revision)
            .with_widgets(vec![
                PanelWidget::metric(
                    "bridge_configured",
                    if snapshot.bridge_configured { 1.0 } else { 0.0 },
                ),
                PanelWidget::metric("game_relays", snapshot.game_relays as f64),
                PanelWidget::metric("discord_relays", snapshot.discord_relays as f64),
                PanelWidget::metric("alerts", snapshot.alerts as f64),
                PanelWidget::metric("linked_accounts", snapshot.linked_accounts as f64),
                PanelWidget::log(lines),
            ])
    }
}

impl Default for DiscordService {
    fn default() -> Self {
        Self::new()
    }
}

/// Wall-clock milliseconds used by the default service clock.
#[must_use]
pub fn system_clock_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

pub fn plugin_meta() -> PluginMeta {
    PluginMeta::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION")).with_api_version(ApiVersion::new(8, 0))
}

pub struct SunriseDiscordPlugin {
    meta: PluginMeta,
    service: Arc<DiscordService>,
}

impl SunriseDiscordPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self::with_service(Arc::new(DiscordService::new()))
    }

    #[must_use]
    pub fn with_service(service: Arc<DiscordService>) -> Self {
        Self {
            meta: plugin_meta(),
            service,
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<DiscordService> {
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

impl Default for SunriseDiscordPlugin {
    fn default() -> Self {
        Self::new()
    }
}

fn register_commands(ctx: &mut PluginContext<'_>, service: Arc<DiscordService>) -> SdkResult<()> {
    let link_service = Arc::clone(&service);
    ctx.register_command(
        CommandSpec::new(COMMAND_NAME)
            .description("Discord bridge and account link commands")
            .usage("/discord <subcommand:choice>")
            .subcommand(
                CommandSpec::new("link")
                    .description("Generate an account link code")
                    .usage("/discord link [code:word] [discord_id:word]")
                    .arg(sunrise_plugin_sdk::command::ArgSpec::optional("code"))
                    .arg(sunrise_plugin_sdk::command::ArgSpec::optional("discord_id")),
            )
            .subcommand(
                CommandSpec::new("status")
                    .description("Show Discord bridge status")
                    .usage("/discord status"),
            ),
        Box::new(move |command_ctx, _server, sink| {
            handle_discord_command(&link_service, command_ctx, sink)
        }),
    )?;
    Ok(())
}

fn handle_discord_command(
    service: &DiscordService,
    ctx: &CommandContext<'_>,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    match ctx.args.first().map(String::as_str) {
        Some("link") => {
            if let (Some(code), Some(discord_id)) = (ctx.args.get(1), ctx.args.get(2)) {
                return match service.complete_link(code, discord_id) {
                    Ok(player) => {
                        let message = format!("[Discord] Linked {player} to Discord account.");
                        sink.send_message(&message);
                        CommandResult::Ok(Some(message))
                    }
                    Err(err) => {
                        let message = format!("[Discord] {err}");
                        sink.send_message(&message);
                        CommandResult::Error(message)
                    }
                };
            }
            let Some(player) = ctx.actor.player_id() else {
                let message = "[Discord] Player-only command.".to_owned();
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let code = service.begin_link(player);
            let message = format!(
                "[Discord] Link code: {code} (valid {} minutes). Run /discord link {code} <discord_id>.",
                LINK_CODE_TTL_MS / 60_000
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some("status") => {
            let snapshot = service.panel_snapshot();
            let message = format!(
                "[Discord] configured={} bridge={} linked={}",
                snapshot.bridge_configured, snapshot.bridge_enabled, snapshot.linked_accounts
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        _ => {
            let usage = "[Discord] Usage: /discord <link|status>".to_owned();
            sink.send_message(&usage);
            CommandResult::Usage(usage)
        }
    }
}

fn online_name(server: &dyn sunrise_plugin_sdk::prelude::ServerContext, id: PlayerId) -> String {
    server
        .online_players()
        .into_iter()
        .find(|player| player.id == id)
        .map(|player| player.name)
        .unwrap_or_else(|| id.to_string())
}

fn register_events(ctx: &mut PluginContext<'_>, service: Arc<DiscordService>) {
    let join_service = Arc::clone(&service);
    ctx.subscribe::<PlayerJoinEvent>(EventPriority::Normal, move |event, server| {
        let name = online_name(server, event.player);
        join_service.record_join(event.player, &name);
    });
    let quit_service = Arc::clone(&service);
    ctx.subscribe::<PlayerQuitEvent>(EventPriority::Normal, move |event, server| {
        let name = online_name(server, event.player);
        quit_service.record_leave(event.player, &name);
    });
    let death_service = Arc::clone(&service);
    ctx.subscribe::<PlayerDeathEvent>(EventPriority::Normal, move |event, server| {
        let name = online_name(server, event.player);
        death_service.record_death(event.player, &name);
    });
}

impl Plugin for SunriseDiscordPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let path = ctx.data_dir().join(SECRETS_FILE);
        match load_credentials(&path) {
            Ok(credentials) => self.service.configure(credentials),
            Err(CredentialError::Missing) => {}
            Err(err) => {
                return Err(SdkError::PluginError(format!(
                    "{PLUGIN_NAME}: rejecting credential file: {err}"
                )));
            }
        }
        register_events(ctx, Arc::clone(&self.service));
        register_commands(ctx, Arc::clone(&self.service))?;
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
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use sunrise_plugin_sdk::live_host::LiveServerHost;
    use sunrise_plugin_sdk::manager::{PluginManager, PluginState};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    const TEST_TOKEN: &str = "discord-secret-token-value-12345";
    const TEST_WEBHOOK: &str =
        "https://discord.com/api/webhooks/123456789/abcdef-secret-webhook-token";

    fn ok<T, E: fmt::Display>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("unexpected error: {err}"),
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "sunrise-discord-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        ok(fs::create_dir_all(&dir));
        dir
    }

    fn write_secret_file(path: &Path, body: &str, mode: u32) {
        let mut file = ok(OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(mode)
            .open(path));
        ok(file.write_all(body.as_bytes()));
        ok(fs::set_permissions(path, fs::Permissions::from_mode(mode)));
    }

    fn valid_toml() -> String {
        format!(
            "token = \"{TEST_TOKEN}\"\nwebhook_url = \"{TEST_WEBHOOK}\"\nguild_id = \"42\"\nchannel_id = \"99\"\nstaff_channel_id = \"100\"\n"
        )
    }

    #[test]
    fn loads_valid_0600_file_and_redacts_debug() {
        let dir = temp_dir("valid");
        let path = dir.join(SECRETS_FILE);
        write_secret_file(&path, &valid_toml(), 0o600);
        let creds = ok(load_credentials(&path));
        assert!(!creds.token.is_empty());
        assert_eq!(creds.token.expose_for_transport(), TEST_TOKEN);
        assert!(creds.webhook_url.is_some());
        let debug = format!("{creds:?}");
        assert!(!debug.contains(TEST_TOKEN));
        assert!(!debug.contains("abcdef-secret-webhook-token"));
        assert!(debug.contains("[REDACTED]"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_bad_permissions() {
        let dir = temp_dir("perms");
        let path = dir.join(SECRETS_FILE);
        write_secret_file(&path, &valid_toml(), 0o644);
        assert_eq!(
            load_credentials(&path),
            Err(CredentialError::BadPermissions(0o644))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_symlink() {
        let dir = temp_dir("symlink");
        let real = dir.join("real.toml");
        write_secret_file(&real, &valid_toml(), 0o600);
        let link = dir.join(SECRETS_FILE);
        ok(std::os::unix::fs::symlink(&real, &link));
        assert_eq!(load_credentials(&link), Err(CredentialError::Symlink));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_missing_empty_and_invalid() {
        let dir = temp_dir("invalid");
        assert_eq!(
            load_credentials(&dir.join("missing.toml")),
            Err(CredentialError::Missing)
        );
        let empty = dir.join("empty.toml");
        write_secret_file(&empty, "", 0o600);
        assert_eq!(load_credentials(&empty), Err(CredentialError::Empty));
        let blank_token = dir.join("blank.toml");
        write_secret_file(&blank_token, "token = \"   \"\n", 0o600);
        assert_eq!(load_credentials(&blank_token), Err(CredentialError::Empty));
        let bad_webhook = dir.join("webhook.toml");
        write_secret_file(
            &bad_webhook,
            "token = \"ok-token\"\nwebhook_url = \"http://example.com/hook\"\n",
            0o600,
        );
        assert_eq!(
            load_credentials(&bad_webhook),
            Err(CredentialError::InvalidWebhook)
        );
        assert_eq!(load_credentials(&dir), Err(CredentialError::NotRegularFile));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_json_contains_zero_secrets() {
        let dir = temp_dir("snapshot");
        let path = dir.join(SECRETS_FILE);
        write_secret_file(&path, &valid_toml(), 0o600);
        let creds = ok(load_credentials(&path));
        let service = DiscordService::new();
        service.configure(creds);
        let _ = service.begin_link(PlayerId::new(7));
        service.record_join(PlayerId::new(7), "Alex");
        service.relay_game_chat("Alex", "hello");
        let json = service.panel_snapshot_json();
        assert!(!json.contains(TEST_TOKEN));
        assert!(!json.contains("abcdef-secret-webhook-token"));
        assert!(!json.contains("discord.com/api/webhooks"));
        let value: serde_json::Value = ok(serde_json::from_str(&json));
        assert_eq!(value["plugin"], PLUGIN_NAME);
        assert_eq!(value["token_configured"], true);
        assert_eq!(value["webhook_configured"], true);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn link_codes_expire_and_link_once() {
        let now = Arc::new(AtomicU64::new(1_000));
        let clock_now = Arc::clone(&now);
        let service =
            DiscordService::with_clock(Arc::new(move || clock_now.load(Ordering::SeqCst)));
        let player = PlayerId::new(11);
        let code = service.begin_link(player);
        assert_eq!(service.complete_link(&code, "discord-123"), Ok(player));
        assert_eq!(
            service.linked_discord_id(player).as_deref(),
            Some("discord-123")
        );
        assert!(service.complete_link(&code, "discord-123").is_err());
        let code2 = service.begin_link(player);
        now.store(1_000 + LINK_CODE_TTL_MS + 1, Ordering::SeqCst);
        assert!(service.complete_link(&code2, "discord-456").is_err());
    }

    #[test]
    fn enable_disable_round_trip_without_credentials() {
        let mut host = LiveServerHost::new();
        let mut manager = PluginManager::new();
        assert!(
            manager
                .register(Box::new(SunriseDiscordPlugin::new()))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
    }
}
