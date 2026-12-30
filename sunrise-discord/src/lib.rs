#![forbid(unsafe_code)]
//! `sunrise-discord`: bidirectional Discord bridge with alerts, staff console and link codes.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::command::{CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::config::ConfigStore;
use sunrise_plugin_sdk::error::{SdkError, SdkResult};
use sunrise_plugin_sdk::event::EventPriority;
use sunrise_plugin_sdk::events::player::{
    AsyncChatEvent, PlayerDeathEvent, PlayerJoinEvent, PlayerQuitEvent,
};
use sunrise_plugin_sdk::folia::FoliaTaskId;
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext};

pub const PLUGIN_NAME: &str = "sunrise-discord";
pub const COMMAND_NAME: &str = "discord";
pub const SECRETS_FILE: &str = "discord-credentials.toml";
pub const CONFIG_PATH: &str = "discord.toml";
pub const STATE_FILE: &str = "discord-state.json";
pub const LINK_CODE_TTL_MS: u64 = 10 * 60 * 1_000;
pub const LINK_CONFIRM_TTL_MS: u64 = 5 * 60 * 1_000;
const MAX_SECRET_FILE_BYTES: u64 = 16 * 1024;
const MAX_OUTBOUND: usize = 64;
const MAX_PENDING_INBOUND: usize = 64;
const MAX_PROCESSED_INBOUND: usize = 256;
const STATE_VERSION: u32 = 1;

mod storage;
use crate::storage::{atomic_write, confined_read_path, confined_write_path};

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
    pub polling_enabled: bool,
    pub poll_interval_ms: u64,
    pub staff_role_ids: Vec<String>,
    pub staff_console_allowlist: Vec<String>,
    pub role_permissions: BTreeMap<String, Vec<String>>,
    pub webhook_max_retries: u32,
    pub webhook_backoff_ms: u64,
    pub circuit_breaker_threshold: u32,
    pub circuit_breaker_cooldown_ms: u64,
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
            polling_enabled: true,
            poll_interval_ms: 5_000,
            staff_role_ids: Vec::new(),
            staff_console_allowlist: vec![
                "say".to_owned(),
                "broadcast".to_owned(),
                "list".to_owned(),
                "tps".to_owned(),
                "save-all".to_owned(),
            ],
            role_permissions: BTreeMap::new(),
            webhook_max_retries: 3,
            webhook_backoff_ms: 250,
            circuit_breaker_threshold: 3,
            circuit_breaker_cooldown_ms: 30_000,
        }
    }
}

/// Loads `discord.toml` from the plugin-scoped store, returning defaults when absent.
pub fn load_config(store: &dyn ConfigStore) -> SdkResult<BridgeConfig> {
    match store.load_raw(CONFIG_PATH)? {
        Some(raw) => toml::from_str::<BridgeConfig>(&raw)
            .map_err(|err| SdkError::ConfigError(format!("invalid {CONFIG_PATH}: {err}"))),
        None => Ok(BridgeConfig::default()),
    }
}

/// Serializes and stores the bridge configuration atomically through `ConfigStore`.
pub fn save_config(store: &dyn ConfigStore, config: &BridgeConfig) -> SdkResult<()> {
    let raw = toml::to_string(config)
        .map_err(|err| SdkError::ConfigError(format!("failed to render {CONFIG_PATH}: {err}")))?;
    store.save_raw(CONFIG_PATH, &raw)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredLink {
    player: PlayerId,
    discord_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredLinkCode {
    code: String,
    player: PlayerId,
    expires_at_ms: u64,
    #[serde(default)]
    confirm_code: Option<String>,
    #[serde(default)]
    discord_id: Option<String>,
    #[serde(default)]
    confirm_expires_at_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct StoredState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    links: Vec<StoredLink>,
    #[serde(default)]
    link_codes: Vec<StoredLinkCode>,
    #[serde(default)]
    stats: DiscordStats,
    #[serde(default)]
    code_counter: u64,
    #[serde(default)]
    last_message_ids: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkConfirmation {
    pub code: String,
    pub confirm_code: String,
    pub expires_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboundMessage {
    pub id: String,
    pub author_id: String,
    pub author_name: String,
    pub content: String,
    pub channel_id: String,
    pub role_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InboundAction {
    RelayChat(String),
    ConsoleCommand(String),
    Ignored,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingConsoleCommand {
    pub author_discord_id: String,
    pub command: String,
}

/// Transport abstraction for Discord REST message polling (off-tick).
pub trait DiscordApiTransport: Send + Sync {
    fn fetch_messages(
        &self,
        channel_id: &str,
        token: &str,
        after_id: Option<&str>,
    ) -> Result<Vec<InboundMessage>, String>;
}

pub struct UreqDiscordApiTransport {
    agent: ureq::Agent,
}

impl UreqDiscordApiTransport {
    #[must_use]
    pub fn new() -> Self {
        Self {
            agent: ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(8))
                .build(),
        }
    }
}

impl Default for UreqDiscordApiTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl DiscordApiTransport for UreqDiscordApiTransport {
    fn fetch_messages(
        &self,
        channel_id: &str,
        token: &str,
        after_id: Option<&str>,
    ) -> Result<Vec<InboundMessage>, String> {
        if channel_id.is_empty() || !valid_secret_component(token) {
            return Err("invalid discord polling configuration".to_owned());
        }
        let mut url =
            format!("https://discord.com/api/v10/channels/{channel_id}/messages?limit=50");
        if let Some(after) = after_id {
            url.push_str("&after=");
            url.push_str(after);
        }
        let response = match self
            .agent
            .get(&url)
            .set("Authorization", &format!("Bot {token}"))
            .set("User-Agent", "sunrise-discord/0.1")
            .call()
        {
            Ok(response) => response,
            Err(ureq::Error::Status(code, _)) => {
                return Err(format!("discord api returned HTTP {code}"));
            }
            Err(_) => return Err("discord api request failed".to_owned()),
        };
        let body = response
            .into_string()
            .map_err(|_| "discord api response was unreadable".to_owned())?;
        let values: Vec<serde_json::Value> = serde_json::from_str(&body)
            .map_err(|_| "discord api returned invalid JSON".to_owned())?;
        let mut messages = Vec::with_capacity(values.len());
        for value in values.into_iter().rev() {
            let id = value.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let author_id = value
                .pointer("/author/id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let author_name = value
                .pointer("/author/username")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let content = value.get("content").and_then(|v| v.as_str()).unwrap_or("");
            if id.is_empty() || author_id.is_empty() {
                continue;
            }
            let role_ids = value
                .pointer("/member/roles")
                .or_else(|| value.pointer("/author/roles"))
                .and_then(|v| v.as_array())
                .map(|roles| {
                    roles
                        .iter()
                        .filter_map(|role| role.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            messages.push(InboundMessage {
                id: id.to_owned(),
                author_id: author_id.to_owned(),
                author_name: author_name.to_owned(),
                content: content.to_owned(),
                channel_id: channel_id.to_owned(),
                role_ids,
            });
        }
        messages.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(messages)
    }
}

/// Transport abstraction so webhook delivery stays off the server tick thread and testable.
pub trait WebhookTransport: Send + Sync {
    fn post_json(&self, url: &str, body: &str) -> Result<(), String>;
}

pub struct UreqWebhookTransport {
    agent: ureq::Agent,
}

impl UreqWebhookTransport {
    #[must_use]
    pub fn new() -> Self {
        Self {
            agent: ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(8))
                .build(),
        }
    }
}

impl Default for UreqWebhookTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl WebhookTransport for UreqWebhookTransport {
    fn post_json(&self, url: &str, body: &str) -> Result<(), String> {
        match self
            .agent
            .post(url)
            .set("Content-Type", "application/json")
            .send_string(body)
        {
            Ok(_) => Ok(()),
            Err(ureq::Error::Status(code, _)) => Err(format!("webhook returned HTTP {code}")),
            Err(_) => Err("webhook request failed".to_owned()),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct WebhookMetrics {
    pub attempted: u64,
    pub delivered: u64,
    pub retries: u64,
    pub failed: u64,
    pub circuit_trips: u64,
    pub dropped: u64,
}

struct WebhookJob {
    url: String,
    body: String,
    max_retries: u32,
    backoff_ms: u64,
    circuit_threshold: u32,
    circuit_cooldown_ms: u64,
}

struct WebhookRuntimeState {
    metrics: WebhookMetrics,
    consecutive_failures: u32,
    circuit_open_until: Option<Instant>,
}

struct WebhookDispatcher {
    sender: Mutex<Option<Sender<WebhookJob>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    runtime: Arc<Mutex<WebhookRuntimeState>>,
}

impl WebhookDispatcher {
    fn new() -> Self {
        Self {
            sender: Mutex::new(None),
            worker: Mutex::new(None),
            runtime: Arc::new(Mutex::new(WebhookRuntimeState {
                metrics: WebhookMetrics::default(),
                consecutive_failures: 0,
                circuit_open_until: None,
            })),
        }
    }

    fn start(&self, transport: Arc<dyn WebhookTransport>) {
        self.stop();
        let (tx, rx) = mpsc::channel::<WebhookJob>();
        let runtime = Arc::clone(&self.runtime);
        let handle = std::thread::Builder::new()
            .name("sunrise-discord-webhook".to_owned())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    {
                        let mut state = runtime.lock().unwrap_or_else(PoisonError::into_inner);
                        if let Some(until) = state.circuit_open_until {
                            if Instant::now() < until {
                                state.metrics.dropped = state.metrics.dropped.saturating_add(1);
                                continue;
                            }
                            state.circuit_open_until = None;
                            state.consecutive_failures = 0;
                        }
                    }
                    let mut delivered = false;
                    let mut attempt = 0u32;
                    loop {
                        attempt = attempt.saturating_add(1);
                        {
                            let mut state = runtime.lock().unwrap_or_else(PoisonError::into_inner);
                            state.metrics.attempted = state.metrics.attempted.saturating_add(1);
                        }
                        let result = transport.post_json(&job.url, &job.body);
                        match result {
                            Ok(()) => {
                                delivered = true;
                                break;
                            }
                            Err(err) => {
                                if attempt > job.max_retries {
                                    let _ = err;
                                    break;
                                }
                                let delay = job.backoff_ms.saturating_mul(1u64 << attempt.min(4));
                                let delay = if err.contains("429")
                                    || err.to_ascii_lowercase().contains("rate")
                                {
                                    delay.saturating_mul(2)
                                } else {
                                    delay
                                };
                                {
                                    let mut state =
                                        runtime.lock().unwrap_or_else(PoisonError::into_inner);
                                    state.metrics.retries = state.metrics.retries.saturating_add(1);
                                }
                                std::thread::sleep(Duration::from_millis(delay.min(30_000)));
                            }
                        }
                    }
                    let mut state = runtime.lock().unwrap_or_else(PoisonError::into_inner);
                    if delivered {
                        state.metrics.delivered = state.metrics.delivered.saturating_add(1);
                        state.consecutive_failures = 0;
                    } else {
                        state.metrics.failed = state.metrics.failed.saturating_add(1);
                        state.consecutive_failures = state.consecutive_failures.saturating_add(1);
                        if job.circuit_threshold > 0
                            && state.consecutive_failures >= job.circuit_threshold
                        {
                            state.circuit_open_until = Some(
                                Instant::now() + Duration::from_millis(job.circuit_cooldown_ms),
                            );
                            state.metrics.circuit_trips =
                                state.metrics.circuit_trips.saturating_add(1);
                        }
                    }
                }
            });
        if let Ok(handle) = handle {
            *self.sender.lock().unwrap_or_else(PoisonError::into_inner) = Some(tx);
            *self.worker.lock().unwrap_or_else(PoisonError::into_inner) = Some(handle);
        }
    }

    fn stop(&self) {
        *self.sender.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let _ = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }

    fn enqueue(
        &self,
        url: &str,
        body: String,
        max_retries: u32,
        backoff_ms: u64,
        circuit_threshold: u32,
        circuit_cooldown_ms: u64,
    ) {
        let sender = self.sender.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(sender) = sender.as_ref() {
            let _ = sender.send(WebhookJob {
                url: url.to_owned(),
                body,
                max_retries,
                backoff_ms,
                circuit_threshold,
                circuit_cooldown_ms,
            });
        }
    }

    fn metrics(&self) -> WebhookMetrics {
        self.runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .metrics
            .clone()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    confirm_code: Option<String>,
    discord_id: Option<String>,
    confirm_expires_at_ms: Option<u64>,
}

struct ServiceState {
    credentials: Option<DiscordCredentials>,
    config: BridgeConfig,
    link_codes: BTreeMap<String, LinkCode>,
    links: BTreeMap<PlayerId, String>,
    last_message_ids: BTreeMap<String, String>,
    pending_mc_messages: VecDeque<String>,
    pending_console_commands: VecDeque<PendingConsoleCommand>,
    processed_inbound: VecDeque<String>,
    role_grants: BTreeMap<PlayerId, BTreeSet<String>>,
    outbound: VecDeque<String>,
    stats: DiscordStats,
    revision: u64,
    code_counter: u64,
}

struct InboundPoller {
    stop: Mutex<Option<Sender<()>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl InboundPoller {
    fn new() -> Self {
        Self {
            stop: Mutex::new(None),
            worker: Mutex::new(None),
        }
    }

    fn stop(&self) {
        *self.stop.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let _ = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }
}

pub struct DiscordService {
    state: Mutex<ServiceState>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    data_dir: Mutex<Option<PathBuf>>,
    write_lock: Arc<Mutex<()>>,
    last_written_revision: Arc<Mutex<u64>>,
    webhook: WebhookDispatcher,
    poller: InboundPoller,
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
                last_message_ids: BTreeMap::new(),
                pending_mc_messages: VecDeque::new(),
                pending_console_commands: VecDeque::new(),
                processed_inbound: VecDeque::new(),
                role_grants: BTreeMap::new(),
                outbound: VecDeque::new(),
                stats: DiscordStats::default(),
                revision: 0,
                code_counter: 0,
            }),
            clock,
            data_dir: Mutex::new(None),
            write_lock: Arc::new(Mutex::new(())),
            last_written_revision: Arc::new(Mutex::new(0)),
            webhook: WebhookDispatcher::new(),
            poller: InboundPoller::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, ServiceState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sets the confined plugin data directory used to persist links and counters.
    pub fn set_data_dir(&self, dir: PathBuf) {
        *self.data_dir.lock().unwrap_or_else(PoisonError::into_inner) = Some(dir);
    }

    /// Starts the off-tick webhook worker with the given transport.
    pub fn start_webhook_dispatch(&self, transport: Arc<dyn WebhookTransport>) {
        self.webhook.start(transport);
    }

    /// Stops the off-tick webhook worker.
    pub fn stop_webhook_dispatch(&self) {
        self.webhook.stop();
    }

    #[must_use]
    pub fn webhook_metrics(&self) -> WebhookMetrics {
        self.webhook.metrics()
    }

    fn poll_settings(&self) -> (bool, u64, Option<String>, Option<String>, Option<String>) {
        let state = self.lock();
        let polling_enabled = state.config.polling_enabled && state.config.bridge_enabled;
        let interval = state.config.poll_interval_ms.clamp(100, 60_000);
        let Some(creds) = state.credentials.as_ref() else {
            return (false, interval, None, None, None);
        };
        (
            polling_enabled && !creds.token.is_empty(),
            interval,
            Some(creds.token.expose_for_transport().to_owned()),
            creds.channel_id.clone(),
            creds.staff_channel_id.clone(),
        )
    }

    fn last_message_id(&self, channel_id: &str) -> Option<String> {
        self.lock().last_message_ids.get(channel_id).cloned()
    }

    /// Starts off-tick Discord message polling; inbound lines are queued for the tick drain.
    pub fn start_inbound_polling(self: &Arc<Self>, transport: Arc<dyn DiscordApiTransport>) {
        self.poller.stop();
        let (tx, rx) = mpsc::channel::<()>();
        let service = Arc::clone(self);
        let handle = std::thread::Builder::new()
            .name("sunrise-discord-poller".to_owned())
            .spawn(move || {
                let mut failures = 0u32;
                loop {
                    let (enabled, interval, token, channel_id, staff_channel_id) =
                        service.poll_settings();
                    if enabled && let Some(token) = token {
                        let mut channels = Vec::new();
                        if let Some(id) = channel_id.filter(|id| !id.is_empty()) {
                            channels.push(id);
                        }
                        if let Some(id) = staff_channel_id
                            .filter(|id| !id.is_empty())
                            .filter(|id| !channels.contains(id))
                        {
                            channels.push(id);
                        }
                        for channel in channels {
                            let after = service.last_message_id(&channel);
                            match transport.fetch_messages(&channel, &token, after.as_deref()) {
                                Ok(messages) => {
                                    failures = 0;
                                    for message in messages {
                                        let _ = service.record_inbound_message(message);
                                    }
                                }
                                Err(_) => {
                                    failures = failures.saturating_add(1);
                                }
                            }
                        }
                    }
                    let backoff = interval.saturating_mul(1u64 << failures.min(5));
                    let wait = backoff.clamp(100, 60_000);
                    match rx.recv_timeout(Duration::from_millis(wait)) {
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                }
            });
        if let Ok(handle) = handle {
            *self
                .poller
                .stop
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(tx);
            *self
                .poller
                .worker
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(handle);
        }
    }

    /// Stops the off-tick inbound poller.
    pub fn stop_inbound_polling(&self) {
        self.poller.stop();
    }

    pub fn reload_config(&self, store: &dyn ConfigStore) -> SdkResult<BridgeConfig> {
        let config = load_config(store)?;
        self.set_config(config.clone());
        Ok(config)
    }

    pub fn persist_config(&self, store: &dyn ConfigStore) -> SdkResult<()> {
        save_config(store, &self.config())
    }

    fn state_snapshot(&self) -> Option<(PathBuf, u64, StoredState)> {
        let dir = self
            .data_dir
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()?;
        let state = self.lock();
        let stored = StoredState {
            version: STATE_VERSION,
            links: state
                .links
                .iter()
                .map(|(player, discord_id)| StoredLink {
                    player: *player,
                    discord_id: discord_id.clone(),
                })
                .collect(),
            link_codes: state
                .link_codes
                .iter()
                .map(|(code, entry)| StoredLinkCode {
                    code: code.clone(),
                    player: entry.player,
                    expires_at_ms: entry.expires_at_ms,
                    confirm_code: entry.confirm_code.clone(),
                    discord_id: entry.discord_id.clone(),
                    confirm_expires_at_ms: entry.confirm_expires_at_ms,
                })
                .collect(),
            stats: state.stats.clone(),
            code_counter: state.code_counter,
            last_message_ids: state.last_message_ids.clone(),
        };
        Some((dir, state.revision, stored))
    }

    /// Restores persisted links, pending codes and counters after a crash or restart.
    pub fn load_state(&self) -> Result<bool, String> {
        let Some(dir) = self
            .data_dir
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        else {
            return Ok(false);
        };
        let path = confined_read_path(&dir, Path::new(STATE_FILE))
            .map_err(|err| format!("resolve {STATE_FILE}: {err}"))?;
        if !path.exists() {
            return Ok(false);
        }
        let bytes = fs::read(&path).map_err(|err| format!("read {}: {err}", path.display()))?;
        let stored: StoredState =
            serde_json::from_slice(&bytes).map_err(|err| format!("parse {STATE_FILE}: {err}"))?;
        if stored.version != STATE_VERSION {
            return Err(format!(
                "unsupported {STATE_FILE} version {} (expected {STATE_VERSION})",
                stored.version
            ));
        }
        let mut state = self.lock();
        state.links = stored
            .links
            .into_iter()
            .filter(|link| valid_secret_component(&link.discord_id))
            .map(|link| (link.player, link.discord_id))
            .collect();
        state.link_codes = stored
            .link_codes
            .into_iter()
            .filter(|entry| !entry.code.trim().is_empty())
            .map(|entry| {
                (
                    entry.code,
                    LinkCode {
                        player: entry.player,
                        expires_at_ms: entry.expires_at_ms,
                        confirm_code: entry.confirm_code,
                        discord_id: entry.discord_id,
                        confirm_expires_at_ms: entry.confirm_expires_at_ms,
                    },
                )
            })
            .collect();
        state.stats = stored.stats;
        state.code_counter = stored.code_counter;
        state.last_message_ids = stored.last_message_ids;
        state.revision = state.revision.saturating_add(1);
        Ok(true)
    }

    /// Atomically persists links and counters without holding the state mutex.
    pub fn persist_state(&self) -> Result<(), String> {
        let Some((dir, revision, stored)) = self.state_snapshot() else {
            return Ok(());
        };
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut last = self
            .last_written_revision
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if revision < *last {
            return Ok(());
        }
        let bytes =
            serde_json::to_vec(&stored).map_err(|err| format!("serialize {STATE_FILE}: {err}"))?;
        let path = confined_write_path(&dir, Path::new(STATE_FILE))
            .map_err(|err| format!("resolve {STATE_FILE}: {err}"))?;
        atomic_write(&path, &bytes).map_err(|err| format!("write {}: {err}", path.display()))?;
        *last = revision;
        Ok(())
    }

    /// Persists state on a background thread off the tick/event path.
    pub fn persist_state_async(&self) {
        let Some((dir, revision, stored)) = self.state_snapshot() else {
            return;
        };
        let write_lock = Arc::clone(&self.write_lock);
        let last_written = Arc::clone(&self.last_written_revision);
        std::thread::spawn(move || {
            let _guard = write_lock.lock().unwrap_or_else(PoisonError::into_inner);
            let mut last = last_written.lock().unwrap_or_else(PoisonError::into_inner);
            if revision < *last {
                return;
            }
            let Ok(bytes) = serde_json::to_vec(&stored) else {
                return;
            };
            let Ok(path) = confined_write_path(&dir, Path::new(STATE_FILE)) else {
                return;
            };
            if atomic_write(&path, &bytes).is_ok() {
                *last = revision;
            }
        });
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

    fn push_outbound(&self, state: &mut ServiceState, line: String) {
        let payload = serde_json::json!({ "content": line });
        self.push_payload(state, line, payload);
    }

    fn push_embed(&self, state: &mut ServiceState, line: String, embed: serde_json::Value) {
        let payload = serde_json::json!({
            "content": line,
            "embeds": [embed],
        });
        self.push_payload(state, line, payload);
    }

    fn push_payload(&self, state: &mut ServiceState, line: String, payload: serde_json::Value) {
        if let Some(url) = state
            .credentials
            .as_ref()
            .and_then(|creds| creds.webhook_url.as_ref())
            .map(SecretString::expose_for_transport)
            && let Ok(body) = serde_json::to_string(&payload)
        {
            self.webhook.enqueue(
                url,
                body,
                state.config.webhook_max_retries.min(10),
                state.config.webhook_backoff_ms,
                state.config.circuit_breaker_threshold,
                state.config.circuit_breaker_cooldown_ms,
            );
        }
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
        let embed = serde_json::json!({
            "title": "Player joined",
            "description": format!("{name} joined the server"),
            "color": 0x57F287u32,
            "fields": [{"name": "Player", "value": name, "inline": true}],
            "footer": {"text": "Sunrise"},
        });
        self.push_embed(&mut state, line, embed);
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
        let embed = serde_json::json!({
            "title": "Player left",
            "description": format!("{name} left the server"),
            "color": 0xED4245u32,
            "fields": [{"name": "Player", "value": name, "inline": true}],
            "footer": {"text": "Sunrise"},
        });
        self.push_embed(&mut state, line, embed);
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
        let embed = serde_json::json!({
            "title": "Player died",
            "description": format!("{name} died"),
            "color": 0x99AAB5u32,
            "fields": [{"name": "Player", "value": name, "inline": true}],
            "footer": {"text": "Sunrise"},
        });
        self.push_embed(&mut state, line, embed);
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
        let embed = serde_json::json!({
            "title": "Advancement made",
            "description": format!("{name} made advancement: {advancement}"),
            "color": 0xFEE75Cu32,
            "fields": [
                {"name": "Player", "value": name, "inline": true},
                {"name": "Advancement", "value": advancement, "inline": true},
            ],
            "footer": {"text": "Sunrise"},
        });
        self.push_embed(&mut state, line, embed);
    }

    pub fn relay_game_chat(&self, sender: &str, message: &str) -> Option<String> {
        let mut state = self.lock();
        if state.credentials.is_none() || !state.config.bridge_enabled {
            return None;
        }
        let line = format!("[{sender}] {message}");
        state.stats.game_relays = state.stats.game_relays.saturating_add(1);
        self.push_outbound(&mut state, line.clone());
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
        self.push_outbound(&mut state, line.clone());
        Some(line)
    }

    pub fn begin_link(&self, player: PlayerId) -> String {
        let now = self.now();
        let code = {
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
                    confirm_code: None,
                    discord_id: None,
                    confirm_expires_at_ms: None,
                },
            );
            state.stats.link_codes_issued = state.stats.link_codes_issued.saturating_add(1);
            state.revision = state.revision.saturating_add(1);
            code
        };
        self.persist_state_async();
        code
    }

    /// Issues the second factor (2FA confirmation) for a pending link code.
    pub fn request_link_confirmation(
        &self,
        code: &str,
        discord_id: &str,
    ) -> Result<LinkConfirmation, String> {
        let trimmed_code = code.trim();
        let trimmed_id = discord_id.trim();
        if trimmed_code.is_empty() || trimmed_id.is_empty() || !valid_secret_component(trimmed_id) {
            return Err("Invalid link code or Discord ID.".to_owned());
        }
        let now = self.now();
        let outcome = (|| {
            let mut state = self.lock();
            let Some(expires) = state
                .link_codes
                .get(trimmed_code)
                .map(|entry| entry.expires_at_ms)
            else {
                return Err("Unknown or expired link code.".to_owned());
            };
            if expires <= now {
                state.link_codes.remove(trimmed_code);
                return Err("Unknown or expired link code.".to_owned());
            }
            state.code_counter = state.code_counter.wrapping_add(1);
            let raw = trimmed_code
                .bytes()
                .chain(trimmed_id.bytes())
                .fold(state.code_counter, |acc, byte| {
                    acc.wrapping_mul(131).wrapping_add(u64::from(byte))
                });
            let confirm = format!("{:06}", (raw ^ now) % 1_000_000);
            let entry = state
                .link_codes
                .get_mut(trimmed_code)
                .ok_or_else(|| "Unknown or expired link code.".to_owned())?;
            entry.confirm_code = Some(confirm.clone());
            entry.discord_id = Some(trimmed_id.to_owned());
            entry.confirm_expires_at_ms = Some(now.saturating_add(LINK_CONFIRM_TTL_MS));
            state.revision = state.revision.saturating_add(1);
            Ok(LinkConfirmation {
                code: trimmed_code.to_owned(),
                confirm_code: confirm,
                expires_at_ms: expires,
            })
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    /// Completes a two-factor account link using the confirmation code.
    pub fn confirm_link(
        &self,
        code: &str,
        discord_id: &str,
        confirm_code: &str,
    ) -> Result<PlayerId, String> {
        let trimmed_code = code.trim();
        let trimmed_id = discord_id.trim();
        let trimmed_confirm = confirm_code.trim();
        if trimmed_code.is_empty()
            || trimmed_id.is_empty()
            || trimmed_confirm.is_empty()
            || !valid_secret_component(trimmed_id)
        {
            return Err("Invalid link code or confirmation code.".to_owned());
        }
        let now = self.now();
        let outcome = {
            let mut state = self.lock();
            let Some(entry) = state.link_codes.get(trimmed_code) else {
                return Err("Unknown or expired link code.".to_owned());
            };
            let expires_at_ms = entry.expires_at_ms;
            let player = entry.player;
            let confirm_code = entry.confirm_code.clone();
            let linked_discord_id = entry.discord_id.clone();
            let confirm_expires_at_ms = entry.confirm_expires_at_ms;
            if expires_at_ms <= now {
                state.link_codes.remove(trimmed_code);
                return Err("Unknown or expired link code.".to_owned());
            }
            let Some(pending_confirm) = confirm_code.as_deref() else {
                return Err("Two-factor confirmation has not been requested.".to_owned());
            };
            if confirm_expires_at_ms.is_none_or(|expiry| expiry <= now) {
                return Err("Confirmation code expired.".to_owned());
            }
            if linked_discord_id.as_deref() != Some(trimmed_id) {
                return Err("Invalid confirmation code.".to_owned());
            }
            if pending_confirm != trimmed_confirm {
                return Err("Invalid confirmation code.".to_owned());
            }
            state.link_codes.remove(trimmed_code);
            state.links.insert(player, trimmed_id.to_owned());
            state.stats.linked_accounts = state.stats.linked_accounts.saturating_add(1);
            state.revision = state.revision.saturating_add(1);
            player
        };
        self.persist_state_async();
        Ok(outcome)
    }

    /// Processes one inbound Discord message and queues any relay or allowlisted console command.
    pub fn record_inbound_message(&self, message: InboundMessage) -> InboundAction {
        let mut state = self.lock();
        if !state.config.bridge_enabled {
            return InboundAction::Ignored;
        }
        let Some(creds) = state.credentials.as_ref() else {
            return InboundAction::Ignored;
        };
        let staff_channel = creds.staff_channel_id.clone();
        let chat_channel = creds.channel_id.clone();
        let channel_id = message.channel_id.clone();
        let is_staff_channel = staff_channel.as_deref() == Some(channel_id.as_str());
        let is_chat_channel = chat_channel.as_deref() == Some(channel_id.as_str());
        if !is_staff_channel && !is_chat_channel {
            return InboundAction::Ignored;
        }
        if state
            .processed_inbound
            .iter()
            .any(|seen| seen == &message.id)
        {
            return InboundAction::Ignored;
        }
        if state.processed_inbound.len() >= MAX_PROCESSED_INBOUND {
            state.processed_inbound.pop_front();
        }
        state.processed_inbound.push_back(message.id.clone());
        let newer = state
            .last_message_ids
            .get(&channel_id)
            .is_none_or(|last| message.id.as_str() > last.as_str());
        if newer {
            state
                .last_message_ids
                .insert(channel_id.clone(), message.id.clone());
        }
        let mut grants = BTreeSet::new();
        for role in &message.role_ids {
            if let Some(nodes) = state.config.role_permissions.get(role) {
                for node in nodes {
                    grants.insert(node.clone());
                }
            }
        }
        let linked_players: Vec<PlayerId> = state
            .links
            .iter()
            .filter(|(_, discord_id)| *discord_id == &message.author_id)
            .map(|(player, _)| *player)
            .collect();
        for player in linked_players {
            if grants.is_empty() {
                state.role_grants.remove(&player);
            } else {
                state.role_grants.insert(player, grants.clone());
            }
        }
        if is_staff_channel {
            if !state.config.staff_console_enabled {
                return InboundAction::Ignored;
            }
            let is_staff = message.role_ids.iter().any(|role| {
                state
                    .config
                    .staff_role_ids
                    .iter()
                    .any(|staff| staff == role)
            });
            if !is_staff {
                return InboundAction::Ignored;
            }
            let trimmed = message.content.trim();
            let command = trimmed.strip_prefix('/').unwrap_or(trimmed).trim();
            if command.is_empty() {
                return InboundAction::Ignored;
            }
            let first = command
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            let allowed = state.config.staff_console_allowlist.iter().any(|entry| {
                let entry = entry.trim().trim_start_matches('/').to_ascii_lowercase();
                entry == "*" || entry == first
            });
            if !allowed {
                return InboundAction::Ignored;
            }
            if state.pending_console_commands.len() >= MAX_PENDING_INBOUND {
                state.pending_console_commands.pop_front();
            }
            state
                .pending_console_commands
                .push_back(PendingConsoleCommand {
                    author_discord_id: message.author_id.clone(),
                    command: command.to_owned(),
                });
            state.stats.staff_commands = state.stats.staff_commands.saturating_add(1);
            state.revision = state.revision.saturating_add(1);
            return InboundAction::ConsoleCommand(command.to_owned());
        }
        let content = message.content.trim();
        if content.is_empty() {
            return InboundAction::Ignored;
        }
        let line = format!("[Discord] {}: {content}", message.author_name);
        if state.pending_mc_messages.len() >= MAX_PENDING_INBOUND {
            state.pending_mc_messages.pop_front();
        }
        state.pending_mc_messages.push_back(line.clone());
        state.stats.discord_relays = state.stats.discord_relays.saturating_add(1);
        state.revision = state.revision.saturating_add(1);
        InboundAction::RelayChat(line)
    }

    #[must_use]
    pub fn drain_mc_messages(&self) -> Vec<String> {
        let mut state = self.lock();
        state.pending_mc_messages.drain(..).collect()
    }

    #[must_use]
    pub fn drain_console_commands(&self) -> Vec<PendingConsoleCommand> {
        let mut state = self.lock();
        state.pending_console_commands.drain(..).collect()
    }

    #[must_use]
    pub fn linked_player_for_discord(&self, discord_id: &str) -> Option<PlayerId> {
        self.lock()
            .links
            .iter()
            .find(|(_, linked)| linked.as_str() == discord_id)
            .map(|(player, _)| *player)
    }

    #[must_use]
    pub fn role_permissions_for(&self, player: PlayerId) -> BTreeSet<String> {
        self.lock()
            .role_grants
            .get(&player)
            .cloned()
            .unwrap_or_default()
    }

    #[must_use]
    pub fn has_role_permission(&self, player: PlayerId, node: &str) -> bool {
        let state = self.lock();
        let Some(grants) = state.role_grants.get(&player) else {
            return false;
        };
        if grants.contains("*") || grants.contains(node) {
            return true;
        }
        grants.iter().any(|grant| {
            grant
                .strip_suffix(".*")
                .is_some_and(|prefix| node.starts_with(prefix))
        })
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
    task: Mutex<Option<FoliaTaskId>>,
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
            task: Mutex::new(None),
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
                    .description("Generate an account link code or request its 2FA confirmation")
                    .usage("/discord link [code:word] [discord_id:word]")
                    .arg(sunrise_plugin_sdk::command::ArgSpec::optional("code"))
                    .arg(sunrise_plugin_sdk::command::ArgSpec::optional("discord_id")),
            )
            .subcommand(
                CommandSpec::new("confirm")
                    .description("Confirm an account link with its 2FA code")
                    .usage("/discord confirm <code:word> <discord_id:word> <confirm:word>")
                    .arg(sunrise_plugin_sdk::command::ArgSpec::required("code"))
                    .arg(sunrise_plugin_sdk::command::ArgSpec::required("discord_id"))
                    .arg(sunrise_plugin_sdk::command::ArgSpec::required("confirm")),
            )
            .subcommand(
                CommandSpec::new("status")
                    .description("Show Discord bridge status")
                    .usage("/discord status"),
            )
            .subcommand(
                CommandSpec::new("advancement")
                    .description("Relay an advancement alert to Discord")
                    .usage("/discord advancement <player> <advancement>")
                    .arg(sunrise_plugin_sdk::command::ArgSpec::required("player"))
                    .arg(sunrise_plugin_sdk::command::ArgSpec::required(
                        "advancement",
                    )),
            )
            .subcommand(
                CommandSpec::new("reload")
                    .description("Reload Discord bridge config")
                    .usage("/discord reload"),
            ),
        Box::new(move |command_ctx, server, sink| {
            handle_discord_command(&link_service, command_ctx, server, sink)
        }),
    )?;
    Ok(())
}

fn handle_discord_command(
    service: &DiscordService,
    ctx: &CommandContext<'_>,
    server: &mut dyn sunrise_plugin_sdk::prelude::ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    match ctx.args.first().map(String::as_str) {
        Some("link") => {
            if let (Some(code), Some(discord_id), Some(confirm)) =
                (ctx.args.get(1), ctx.args.get(2), ctx.args.get(3))
            {
                return match service.confirm_link(code, discord_id, confirm) {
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
            if let (Some(code), Some(discord_id)) = (ctx.args.get(1), ctx.args.get(2)) {
                return match service.request_link_confirmation(code, discord_id) {
                    Ok(challenge) => {
                        let message = format!(
                            "[Discord] Two-factor confirmation: {} (valid {} minutes). Run /discord confirm {} {} {}.",
                            challenge.confirm_code,
                            LINK_CONFIRM_TTL_MS / 60_000,
                            challenge.code,
                            discord_id,
                            challenge.confirm_code
                        );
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
        Some("confirm") => {
            let (Some(code), Some(discord_id), Some(confirm)) =
                (ctx.args.get(1), ctx.args.get(2), ctx.args.get(3))
            else {
                let usage = "/discord confirm <code:word> <discord_id:word> <confirm:word>";
                sink.send_message(usage);
                return CommandResult::Usage(usage.to_owned());
            };
            match service.confirm_link(code, discord_id, confirm) {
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
            }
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
        Some("advancement") => {
            let (Some(raw_player), Some(_)) = (ctx.args.get(1), ctx.args.get(2)) else {
                let usage = "/discord advancement <player> <advancement>";
                sink.send_message(usage);
                return CommandResult::Usage(usage.to_owned());
            };
            let Some(target) = server
                .player_by_name(raw_player)
                .or_else(|| server.offline_player_by_name(raw_player).map(|p| p.id()))
            else {
                let message = format!("[Discord] Player '{raw_player}' was not found.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let advancement = ctx.args[2..].join(" ");
            service.record_advancement(target, raw_player, &advancement);
            let message = format!("[Discord] Advancement relayed for {raw_player}.");
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some("reload") => {
            let store =
                sunrise_plugin_sdk::config::ScopedConfigStore::new(server.config(), PLUGIN_NAME);
            match service.reload_config(&store) {
                Ok(config) => {
                    let message = format!(
                        "[Discord] Reloaded config: bridge={} alerts={}/{}/{}/{}",
                        config.bridge_enabled,
                        config.join_alerts,
                        config.leave_alerts,
                        config.death_alerts,
                        config.advancement_alerts
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("[Discord] Reload failed: {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        _ => {
            let usage =
                "[Discord] Usage: /discord <link|confirm|status|advancement|reload>".to_owned();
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
    let chat_service = Arc::clone(&service);
    ctx.subscribe::<AsyncChatEvent>(EventPriority::Normal, move |event, server| {
        if event.cancelled {
            return;
        }
        let name = online_name(server, event.player);
        let text = event.message.to_plain_text();
        let _ = chat_service.relay_game_chat(&name, &text);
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
        let config_result = {
            let store = ctx.config();
            let loaded = load_config(&store);
            if !store.exists(CONFIG_PATH) {
                let config = BridgeConfig::default();
                save_config(&store, &config)?;
                Ok(config)
            } else {
                loaded
            }
        };
        match config_result {
            Ok(config) => self.service.set_config(config),
            Err(err) => ctx.logger().warn(
                PLUGIN_NAME,
                &format!("failed to load config, using defaults: {err}"),
            ),
        }
        self.service.set_data_dir(ctx.data_dir());
        if let Err(err) = self.service.load_state() {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to load state: {err}"));
        }
        self.service
            .start_webhook_dispatch(Arc::new(UreqWebhookTransport::new()));
        self.service
            .start_inbound_polling(Arc::new(UreqDiscordApiTransport::new()));
        let owner = ctx.folia_owner();
        let drain_service = Arc::clone(&self.service);
        let task = ctx.server().global_scheduler_mut().run_at_fixed_rate(
            &owner,
            1,
            1,
            Box::new(move |server, _handle| {
                for line in drain_service.drain_mc_messages() {
                    server.broadcast(&Component::text(line));
                }
                for pending in drain_service.drain_console_commands() {
                    if let Some(player) =
                        drain_service.linked_player_for_discord(&pending.author_discord_id)
                    {
                        let command = format!("/{}", pending.command.trim_start_matches('/'));
                        let _ = server.with_player(player, &mut |target| {
                            let _ = target.perform_command(&command);
                        });
                    }
                }
            }),
        )?;
        *self.task.lock().unwrap_or_else(PoisonError::into_inner) = Some(task);
        register_events(ctx, Arc::clone(&self.service));
        register_commands(ctx, Arc::clone(&self.service))?;
        ctx.register_service(Arc::clone(&self.service))?;
        ctx.logger().info(PLUGIN_NAME, "enabled");
        Ok(())
    }

    fn on_disable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let task = self
            .task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(id) = task {
            let owner = ctx.folia_owner();
            let _ = ctx.server().global_scheduler_mut().cancel(&owner, id);
        }
        self.service.stop_inbound_polling();
        self.service.stop_webhook_dispatch();
        let persist_result = {
            let store = ctx.config();
            self.service.persist_config(&store)
        };
        if let Err(err) = persist_result {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to persist config: {err}"));
        }
        if let Err(err) = self.service.persist_state() {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to persist state: {err}"));
        }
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
        assert!(
            service
                .confirm_link(&code, "discord-123", "000000")
                .is_err()
        );
        let challenge = ok(service.request_link_confirmation(&code, "discord-123"));
        assert_eq!(challenge.confirm_code.len(), 6);
        assert!(service.confirm_link(&code, "discord-123", "wrong").is_err());
        assert_eq!(
            service.confirm_link(&code, "discord-123", &challenge.confirm_code),
            Ok(player)
        );
        assert_eq!(
            service.linked_discord_id(player).as_deref(),
            Some("discord-123")
        );
        assert!(
            service
                .confirm_link(&code, "discord-123", &challenge.confirm_code)
                .is_err()
        );
        let code2 = service.begin_link(player);
        let challenge2 = ok(service.request_link_confirmation(&code2, "discord-456"));
        now.store(1_000 + LINK_CODE_TTL_MS + 1, Ordering::SeqCst);
        assert!(
            service
                .confirm_link(&code2, "discord-456", &challenge2.confirm_code)
                .is_err()
        );
        let code3 = service.begin_link(player);
        let challenge3 = ok(service.request_link_confirmation(&code3, "discord-789"));
        now.store(
            1_000 + LINK_CODE_TTL_MS + 1 + LINK_CONFIRM_TTL_MS + 1,
            Ordering::SeqCst,
        );
        assert!(
            service
                .confirm_link(&code3, "discord-789", &challenge3.confirm_code)
                .is_err()
        );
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

    struct MockTransport {
        tx: std::sync::mpsc::Sender<(String, String, std::thread::ThreadId)>,
    }

    impl WebhookTransport for MockTransport {
        fn post_json(&self, url: &str, body: &str) -> Result<(), String> {
            let _ = self
                .tx
                .send((url.to_owned(), body.to_owned(), std::thread::current().id()));
            Ok(())
        }
    }

    #[test]
    fn webhook_dispatch_runs_off_tick_and_posts_json() {
        let dir = temp_dir("dispatch");
        let path = dir.join(SECRETS_FILE);
        write_secret_file(&path, &valid_toml(), 0o600);
        let creds = ok(load_credentials(&path));
        let (tx, rx) = std::sync::mpsc::channel();
        let service = DiscordService::new();
        service.start_webhook_dispatch(Arc::new(MockTransport { tx }));
        service.configure(creds);
        service.record_join(PlayerId::new(7), "Alex");
        let (url, body, thread_id) = ok(rx.recv_timeout(Duration::from_secs(2)));
        assert_eq!(url, TEST_WEBHOOK);
        let value: serde_json::Value = ok(serde_json::from_str(&body));
        assert!(
            value["content"]
                .as_str()
                .is_some_and(|line| line.contains("Alex joined"))
        );
        assert_ne!(thread_id, std::thread::current().id());
        service.stop_webhook_dispatch();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_restart_restores_links_and_config_round_trips() {
        let dir = temp_dir("restart");
        let path = dir.join(SECRETS_FILE);
        write_secret_file(&path, &valid_toml(), 0o600);
        let creds = ok(load_credentials(&path));
        let service = DiscordService::new();
        service.set_data_dir(dir.clone());
        service.configure(creds);
        let player = PlayerId::new(42);
        let code = service.begin_link(player);
        let challenge = ok(service.request_link_confirmation(&code, "discord-42"));
        assert_eq!(
            ok(service.confirm_link(&code, "discord-42", &challenge.confirm_code)),
            player
        );
        ok(service.persist_state());

        let restarted = DiscordService::new();
        restarted.set_data_dir(dir.clone());
        assert!(ok(restarted.load_state()));
        assert_eq!(
            restarted.linked_discord_id(player).as_deref(),
            Some("discord-42")
        );

        let store = sunrise_plugin_sdk::config::MemoryConfigStore::new();
        let config = BridgeConfig {
            join_alerts: false,
            staff_console_enabled: false,
            ..BridgeConfig::default()
        };
        ok(save_config(&store, &config));
        assert_eq!(ok(load_config(&store)), config);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn state_paths_reject_traversal_and_symlinks() {
        let dir = temp_dir("confined");
        ok(fs::create_dir_all(dir.join("real")));
        ok(std::os::unix::fs::symlink(
            dir.join("real"),
            dir.join("link"),
        ));
        assert!(crate::storage::confined_write_path(&dir, Path::new("../escape.json")).is_err());
        assert!(crate::storage::confined_write_path(&dir, Path::new("link/state.json")).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
    #[test]
    fn inbound_relay_staff_console_allowlist_and_role_sync() {
        let dir = temp_dir("inbound");
        let path = dir.join(SECRETS_FILE);
        write_secret_file(&path, &valid_toml(), 0o600);
        let creds = ok(load_credentials(&path));
        let service = DiscordService::new();
        service.configure(creds);
        let mut role_permissions = BTreeMap::new();
        role_permissions.insert(
            "role-staff".to_owned(),
            vec!["sunrise.staff".to_owned(), "sunrise.mail.*".to_owned()],
        );
        service.set_config(BridgeConfig {
            staff_role_ids: vec!["role-staff".to_owned()],
            staff_console_allowlist: vec!["say".to_owned(), "tps".to_owned()],
            role_permissions,
            ..BridgeConfig::default()
        });
        let player = PlayerId::new(7);
        let code = service.begin_link(player);
        let challenge = ok(service.request_link_confirmation(&code, "discord-123"));
        ok(service.confirm_link(&code, "discord-123", &challenge.confirm_code));

        let chat = InboundMessage {
            id: "1".to_owned(),
            author_id: "discord-123".to_owned(),
            author_name: "Alex".to_owned(),
            content: "hello mc".to_owned(),
            channel_id: "99".to_owned(),
            role_ids: vec!["role-staff".to_owned()],
        };
        assert_eq!(
            service.record_inbound_message(chat.clone()),
            InboundAction::RelayChat("[Discord] Alex: hello mc".to_owned())
        );
        assert_eq!(service.record_inbound_message(chat), InboundAction::Ignored);
        assert_eq!(
            service.drain_mc_messages(),
            vec!["[Discord] Alex: hello mc"]
        );
        assert!(service.drain_mc_messages().is_empty());
        assert!(service.has_role_permission(player, "sunrise.staff"));
        assert!(service.has_role_permission(player, "sunrise.mail.admin"));
        assert!(!service.has_role_permission(player, "sunrise.other"));
        assert_eq!(service.role_permissions_for(player).len(), 2);

        let staff = InboundMessage {
            id: "2".to_owned(),
            author_id: "discord-123".to_owned(),
            author_name: "Alex".to_owned(),
            content: "/say hello".to_owned(),
            channel_id: "100".to_owned(),
            role_ids: vec!["role-staff".to_owned()],
        };
        assert_eq!(
            service.record_inbound_message(staff),
            InboundAction::ConsoleCommand("say hello".to_owned())
        );
        let commands = service.drain_console_commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].author_discord_id, "discord-123");
        assert_eq!(commands[0].command, "say hello");

        let blocked = InboundMessage {
            id: "3".to_owned(),
            author_id: "discord-123".to_owned(),
            author_name: "Alex".to_owned(),
            content: "stop".to_owned(),
            channel_id: "100".to_owned(),
            role_ids: vec!["role-staff".to_owned()],
        };
        assert_eq!(
            service.record_inbound_message(blocked),
            InboundAction::Ignored
        );
        let unauthorized = InboundMessage {
            id: "4".to_owned(),
            author_id: "discord-123".to_owned(),
            author_name: "Alex".to_owned(),
            content: "say nope".to_owned(),
            channel_id: "100".to_owned(),
            role_ids: vec![],
        };
        assert_eq!(
            service.record_inbound_message(unauthorized),
            InboundAction::Ignored
        );
        let _ = fs::remove_dir_all(&dir);
    }

    struct PollTransport {
        tx: std::sync::mpsc::Sender<(String, String, Option<String>)>,
    }

    impl DiscordApiTransport for PollTransport {
        fn fetch_messages(
            &self,
            channel_id: &str,
            token: &str,
            after_id: Option<&str>,
        ) -> Result<Vec<InboundMessage>, String> {
            let _ = self.tx.send((
                channel_id.to_owned(),
                token.to_owned(),
                after_id.map(str::to_owned),
            ));
            Ok(Vec::new())
        }
    }

    #[test]
    fn inbound_polling_runs_off_tick() {
        let dir = temp_dir("poll");
        let path = dir.join(SECRETS_FILE);
        write_secret_file(&path, &valid_toml(), 0o600);
        let creds = ok(load_credentials(&path));
        let service = Arc::new(DiscordService::new());
        service.configure(creds);
        service.set_config(BridgeConfig {
            poll_interval_ms: 100,
            ..BridgeConfig::default()
        });
        let (tx, rx) = std::sync::mpsc::channel();
        service.start_inbound_polling(Arc::new(PollTransport { tx }));
        let (channel, token, after) = ok(rx.recv_timeout(Duration::from_secs(2)));
        assert_eq!(channel, "99");
        assert_eq!(token, TEST_TOKEN);
        assert_eq!(after, None);
        let (staff_channel, _, _) = ok(rx.recv_timeout(Duration::from_secs(2)));
        assert_eq!(staff_channel, "100");
        service.stop_inbound_polling();
        let _ = fs::remove_dir_all(&dir);
    }

    struct FlakyTransport {
        attempts: std::sync::Arc<std::sync::atomic::AtomicU64>,
        tx: std::sync::mpsc::Sender<(String, String)>,
    }

    impl WebhookTransport for FlakyTransport {
        fn post_json(&self, url: &str, body: &str) -> Result<(), String> {
            let count = self
                .attempts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if count == 0 {
                Err("webhook returned HTTP 429".to_owned())
            } else {
                let _ = self.tx.send((url.to_owned(), body.to_owned()));
                Ok(())
            }
        }
    }

    #[test]
    fn webhook_embeds_retry_and_rate_limit_backoff() {
        let dir = temp_dir("retry");
        let path = dir.join(SECRETS_FILE);
        write_secret_file(&path, &valid_toml(), 0o600);
        let creds = ok(load_credentials(&path));
        let (tx, rx) = std::sync::mpsc::channel();
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let service = DiscordService::new();
        service.set_config(BridgeConfig {
            webhook_max_retries: 2,
            webhook_backoff_ms: 1,
            ..BridgeConfig::default()
        });
        service.start_webhook_dispatch(Arc::new(FlakyTransport {
            attempts: std::sync::Arc::clone(&attempts),
            tx,
        }));
        service.configure(creds);
        service.record_join(PlayerId::new(7), "Alex");
        let (url, body) = ok(rx.recv_timeout(Duration::from_secs(2)));
        assert_eq!(url, TEST_WEBHOOK);
        let value: serde_json::Value = ok(serde_json::from_str(&body));
        assert!(
            value["content"]
                .as_str()
                .is_some_and(|line| line.contains("Alex joined"))
        );
        assert_eq!(value["embeds"][0]["title"], "Player joined");
        let metrics = service.webhook_metrics();
        assert_eq!(metrics.delivered, 1);
        assert!(metrics.retries >= 1);
        service.stop_webhook_dispatch();
        let _ = fs::remove_dir_all(&dir);
    }

    struct AlwaysFailTransport {
        attempts: std::sync::Arc<std::sync::atomic::AtomicU64>,
    }

    impl WebhookTransport for AlwaysFailTransport {
        fn post_json(&self, _url: &str, _body: &str) -> Result<(), String> {
            self.attempts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err("webhook request failed".to_owned())
        }
    }

    #[test]
    fn webhook_circuit_breaker_opens_and_drops_jobs() {
        let dir = temp_dir("circuit");
        let path = dir.join(SECRETS_FILE);
        write_secret_file(&path, &valid_toml(), 0o600);
        let creds = ok(load_credentials(&path));
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let service = DiscordService::new();
        service.set_config(BridgeConfig {
            webhook_max_retries: 0,
            webhook_backoff_ms: 1,
            circuit_breaker_threshold: 1,
            circuit_breaker_cooldown_ms: 5_000,
            ..BridgeConfig::default()
        });
        service.start_webhook_dispatch(Arc::new(AlwaysFailTransport {
            attempts: std::sync::Arc::clone(&attempts),
        }));
        service.configure(creds);
        service.record_join(PlayerId::new(7), "Alex");
        let deadline = Instant::now() + Duration::from_secs(2);
        while service.webhook_metrics().circuit_trips == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(service.webhook_metrics().circuit_trips, 1);
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
        service.record_join(PlayerId::new(8), "Sam");
        let deadline = Instant::now() + Duration::from_secs(2);
        while service.webhook_metrics().dropped == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(service.webhook_metrics().dropped, 1);
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
        service.stop_webhook_dispatch();
        let _ = fs::remove_dir_all(&dir);
    }
}
