#![forbid(unsafe_code)]
//! `sunrise-friends`: friend requests, online status and cooldown-limited friend teleports.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::config::ConfigStore;
use sunrise_plugin_sdk::error::SdkResult;
use sunrise_plugin_sdk::event::EventPriority;
use sunrise_plugin_sdk::events::player::{PlayerJoinEvent, PlayerQuitEvent};
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext};

pub const PLUGIN_NAME: &str = "sunrise-friends";
pub const COMMAND_NAME: &str = "friend";
pub const FRIEND_PREFIX: &str = "[Friends]";
pub const DEFAULT_TP_COOLDOWN_MS: u64 = 60_000;
pub const CONFIG_PATH: &str = "friends.toml";
pub const STATE_FILE: &str = "friends-state.json";
const STATE_VERSION: u32 = 1;
const MAX_RECENT: usize = 20;

mod storage;
use crate::storage::{atomic_write, confined_read_path, confined_write_path};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FriendsConfig {
    pub tp_cooldown_ms: u64,
    pub notify_on_request: bool,
    pub notify_on_join: bool,
}

impl Default for FriendsConfig {
    fn default() -> Self {
        Self {
            tp_cooldown_ms: DEFAULT_TP_COOLDOWN_MS,
            notify_on_request: true,
            notify_on_join: true,
        }
    }
}

impl FriendsConfig {
    #[must_use]
    pub fn normalized(mut self) -> Self {
        self.tp_cooldown_ms = self.tp_cooldown_ms.min(24 * 60 * 60 * 1_000);
        self
    }
}

pub fn load_config(store: &dyn ConfigStore) -> SdkResult<FriendsConfig> {
    match store.load_raw(CONFIG_PATH)? {
        Some(raw) => toml::from_str::<FriendsConfig>(&raw)
            .map(FriendsConfig::normalized)
            .map_err(|err| {
                sunrise_plugin_sdk::error::SdkError::ConfigError(format!(
                    "invalid {CONFIG_PATH}: {err}"
                ))
            }),
        None => Ok(FriendsConfig::default().normalized()),
    }
}

pub fn save_config(store: &dyn ConfigStore, config: &FriendsConfig) -> SdkResult<()> {
    let normalized = config.clone().normalized();
    let raw = toml::to_string(&normalized).map_err(|err| {
        sunrise_plugin_sdk::error::SdkError::ConfigError(format!(
            "failed to render {CONFIG_PATH}: {err}"
        ))
    })?;
    store.save_raw(CONFIG_PATH, &raw)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FriendError {
    SelfAction,
    AlreadyFriends,
    RequestAlreadySent,
    NoRequest,
    NotFriends,
    FriendOffline,
    Cooldown { wait_ms: u64 },
    Blocked,
    NotBlocked,
}

impl fmt::Display for FriendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SelfAction => f.write_str("you cannot target yourself"),
            Self::AlreadyFriends => f.write_str("you are already friends"),
            Self::RequestAlreadySent => f.write_str("a friend request is already pending"),
            Self::NoRequest => f.write_str("no pending friend request from that player"),
            Self::NotFriends => f.write_str("that player is not your friend"),
            Self::FriendOffline => f.write_str("that friend is offline"),
            Self::Cooldown { wait_ms } => {
                write!(
                    f,
                    "teleport cooldown active: wait {}s",
                    wait_ms.div_ceil(1_000)
                )
            }
            Self::Blocked => f.write_str("that player is blocked"),
            Self::NotBlocked => f.write_str("that player is not blocked"),
        }
    }
}

impl std::error::Error for FriendError {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FriendStatus {
    pub player: PlayerId,
    pub online: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredCooldown {
    actor: PlayerId,
    target: PlayerId,
    last_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct StoredState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    friends: BTreeMap<PlayerId, BTreeSet<PlayerId>>,
    #[serde(default)]
    incoming: BTreeMap<PlayerId, BTreeSet<PlayerId>>,
    #[serde(default)]
    blocks: BTreeMap<PlayerId, BTreeSet<PlayerId>>,
    #[serde(default)]
    cooldowns: Vec<StoredCooldown>,
    #[serde(default)]
    recent: Vec<String>,
    #[serde(default)]
    requests_sent: u64,
    #[serde(default)]
    requests_accepted: u64,
    #[serde(default)]
    teleports: u64,
}

struct ServiceState {
    config: FriendsConfig,
    friends: BTreeMap<PlayerId, BTreeSet<PlayerId>>,
    incoming: BTreeMap<PlayerId, BTreeSet<PlayerId>>,
    blocks: BTreeMap<PlayerId, BTreeSet<PlayerId>>,
    notifications: BTreeMap<PlayerId, VecDeque<String>>,
    online: BTreeSet<PlayerId>,
    last_tp: BTreeMap<(PlayerId, PlayerId), u64>,
    recent: VecDeque<String>,
    requests_sent: u64,
    requests_accepted: u64,
    teleports: u64,
    revision: u64,
}

pub struct FriendService {
    state: Mutex<ServiceState>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    data_dir: Mutex<Option<PathBuf>>,
    write_lock: Arc<Mutex<()>>,
    last_written_revision: Arc<Mutex<u64>>,
}

impl FriendService {
    #[must_use]
    pub fn new() -> Self {
        Self::with_clock(Arc::new(system_clock_millis), DEFAULT_TP_COOLDOWN_MS)
    }

    #[must_use]
    pub fn with_clock(clock: Arc<dyn Fn() -> u64 + Send + Sync>, tp_cooldown_ms: u64) -> Self {
        Self {
            state: Mutex::new(ServiceState {
                config: FriendsConfig {
                    tp_cooldown_ms,
                    ..FriendsConfig::default()
                }
                .normalized(),
                friends: BTreeMap::new(),
                incoming: BTreeMap::new(),
                blocks: BTreeMap::new(),
                notifications: BTreeMap::new(),
                online: BTreeSet::new(),
                last_tp: BTreeMap::new(),
                recent: VecDeque::new(),
                requests_sent: 0,
                requests_accepted: 0,
                teleports: 0,
                revision: 0,
            }),
            clock,
            data_dir: Mutex::new(None),
            write_lock: Arc::new(Mutex::new(())),
            last_written_revision: Arc::new(Mutex::new(0)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, ServiceState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set_data_dir(&self, dir: PathBuf) {
        *self.data_dir.lock().unwrap_or_else(PoisonError::into_inner) = Some(dir);
    }

    #[must_use]
    pub fn config(&self) -> FriendsConfig {
        self.lock().config.clone()
    }

    pub fn replace_config(&self, config: FriendsConfig) {
        self.lock().config = config.normalized();
    }

    pub fn reload_config(&self, store: &dyn ConfigStore) -> SdkResult<FriendsConfig> {
        let config = load_config(store)?;
        self.replace_config(config.clone());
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
        let cooldowns = state
            .last_tp
            .iter()
            .map(|((actor, target), last_ms)| StoredCooldown {
                actor: *actor,
                target: *target,
                last_ms: *last_ms,
            })
            .collect();
        Some((
            dir,
            state.revision,
            StoredState {
                version: STATE_VERSION,
                friends: state.friends.clone(),
                incoming: state.incoming.clone(),
                blocks: state.blocks.clone(),
                cooldowns,
                recent: state.recent.iter().cloned().collect(),
                requests_sent: state.requests_sent,
                requests_accepted: state.requests_accepted,
                teleports: state.teleports,
            },
        ))
    }

    /// Restores friends, pending requests, blocks and teleport cooldowns after restart.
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
        let bytes =
            std::fs::read(&path).map_err(|err| format!("read {}: {err}", path.display()))?;
        let stored: StoredState =
            serde_json::from_slice(&bytes).map_err(|err| format!("parse {STATE_FILE}: {err}"))?;
        if stored.version != STATE_VERSION {
            return Err(format!(
                "unsupported {STATE_FILE} version {} (expected {STATE_VERSION})",
                stored.version
            ));
        }
        let mut state = self.lock();
        state.friends = stored.friends;
        state.incoming = stored.incoming;
        state.blocks = stored.blocks;
        state.last_tp = stored
            .cooldowns
            .into_iter()
            .map(|entry| ((entry.actor, entry.target), entry.last_ms))
            .collect();
        state.recent = stored.recent.into_iter().collect();
        state.requests_sent = stored.requests_sent;
        state.requests_accepted = stored.requests_accepted;
        state.teleports = stored.teleports;
        state.revision = state.revision.saturating_add(1);
        Ok(true)
    }

    /// Atomically persists friend state without holding the state mutex.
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

    fn blocked_between(state: &ServiceState, first: PlayerId, second: PlayerId) -> bool {
        state
            .blocks
            .get(&first)
            .is_some_and(|set| set.contains(&second))
            || state
                .blocks
                .get(&second)
                .is_some_and(|set| set.contains(&first))
    }

    fn push_notification(state: &mut ServiceState, player: PlayerId, line: String) {
        let queue = state.notifications.entry(player).or_default();
        if queue.len() >= 32 {
            queue.pop_front();
        }
        queue.push_back(line);
    }

    fn record(state: &mut ServiceState, line: String) {
        if state.recent.len() >= MAX_RECENT {
            state.recent.pop_front();
        }
        state.recent.push_back(line);
        state.revision = state.revision.saturating_add(1);
    }

    pub fn send_request(&self, from: PlayerId, to: PlayerId) -> Result<(), FriendError> {
        if from == to {
            return Err(FriendError::SelfAction);
        }
        let outcome = (|| {
            let mut state = self.lock();
            if Self::blocked_between(&state, from, to) {
                return Err(FriendError::Blocked);
            }
            if state
                .friends
                .get(&from)
                .is_some_and(|set| set.contains(&to))
            {
                return Err(FriendError::AlreadyFriends);
            }
            if state
                .incoming
                .get(&to)
                .is_some_and(|set| set.contains(&from))
            {
                return Err(FriendError::RequestAlreadySent);
            }
            if state
                .incoming
                .get(&from)
                .is_some_and(|set| set.contains(&to))
            {
                return Err(FriendError::RequestAlreadySent);
            }
            state.incoming.entry(to).or_default().insert(from);
            state.requests_sent = state.requests_sent.saturating_add(1);
            if state.config.notify_on_request {
                Self::push_notification(&mut state, to, format!("Friend request from {from}."));
            }
            Self::record(&mut state, "friend request sent".to_owned());
            Ok(())
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    pub fn accept_request(&self, actor: PlayerId, requester: PlayerId) -> Result<(), FriendError> {
        if actor == requester {
            return Err(FriendError::SelfAction);
        }
        let outcome = (|| {
            let mut state = self.lock();
            if Self::blocked_between(&state, actor, requester) {
                return Err(FriendError::Blocked);
            }
            let Some(pending) = state.incoming.get_mut(&actor) else {
                return Err(FriendError::NoRequest);
            };
            if !pending.remove(&requester) {
                return Err(FriendError::NoRequest);
            }
            if pending.is_empty() {
                state.incoming.remove(&actor);
            }
            state.friends.entry(actor).or_default().insert(requester);
            state.friends.entry(requester).or_default().insert(actor);
            state.requests_accepted = state.requests_accepted.saturating_add(1);
            if state.config.notify_on_request {
                Self::push_notification(
                    &mut state,
                    requester,
                    format!("Friend request accepted by {actor}."),
                );
            }
            Self::record(&mut state, "friend request accepted".to_owned());
            Ok(())
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    pub fn decline_request(&self, actor: PlayerId, requester: PlayerId) -> Result<(), FriendError> {
        if actor == requester {
            return Err(FriendError::SelfAction);
        }
        let outcome = (|| {
            let mut state = self.lock();
            let Some(pending) = state.incoming.get_mut(&actor) else {
                return Err(FriendError::NoRequest);
            };
            if !pending.remove(&requester) {
                return Err(FriendError::NoRequest);
            }
            if pending.is_empty() {
                state.incoming.remove(&actor);
            }
            if state.config.notify_on_request {
                Self::push_notification(
                    &mut state,
                    requester,
                    format!("Friend request declined by {actor}."),
                );
            }
            Self::record(&mut state, "friend request declined".to_owned());
            Ok(())
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    pub fn cancel_request(&self, from: PlayerId, to: PlayerId) -> Result<(), FriendError> {
        if from == to {
            return Err(FriendError::SelfAction);
        }
        let outcome = (|| {
            let mut state = self.lock();
            let Some(pending) = state.incoming.get_mut(&to) else {
                return Err(FriendError::NoRequest);
            };
            if !pending.remove(&from) {
                return Err(FriendError::NoRequest);
            }
            if pending.is_empty() {
                state.incoming.remove(&to);
            }
            Self::record(&mut state, "friend request cancelled".to_owned());
            Ok(())
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    pub fn remove_friend(&self, actor: PlayerId, target: PlayerId) -> Result<(), FriendError> {
        let outcome = (|| {
            let mut state = self.lock();
            let removed = state
                .friends
                .get_mut(&actor)
                .is_some_and(|set| set.remove(&target));
            if !removed {
                return Err(FriendError::NotFriends);
            }
            if let Some(reverse) = state.friends.get_mut(&target) {
                reverse.remove(&actor);
                if reverse.is_empty() {
                    state.friends.remove(&target);
                }
            }
            Self::record(&mut state, "friend removed".to_owned());
            Ok(())
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    pub fn block(&self, actor: PlayerId, target: PlayerId) -> Result<(), FriendError> {
        if actor == target {
            return Err(FriendError::SelfAction);
        }
        let outcome = {
            let mut state = self.lock();
            state.blocks.entry(actor).or_default().insert(target);
            if let Some(set) = state.friends.get_mut(&actor) {
                set.remove(&target);
                if set.is_empty() {
                    state.friends.remove(&actor);
                }
            }
            if let Some(set) = state.friends.get_mut(&target) {
                set.remove(&actor);
                if set.is_empty() {
                    state.friends.remove(&target);
                }
            }
            if let Some(set) = state.incoming.get_mut(&actor) {
                set.remove(&target);
                if set.is_empty() {
                    state.incoming.remove(&actor);
                }
            }
            if let Some(set) = state.incoming.get_mut(&target) {
                set.remove(&actor);
                if set.is_empty() {
                    state.incoming.remove(&target);
                }
            }
            Self::record(&mut state, "friend blocked".to_owned());
            Ok(())
        };
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    pub fn unblock(&self, actor: PlayerId, target: PlayerId) -> Result<(), FriendError> {
        if actor == target {
            return Err(FriendError::SelfAction);
        }
        let outcome = (|| {
            let mut state = self.lock();
            let Some(set) = state.blocks.get_mut(&actor) else {
                return Err(FriendError::NotBlocked);
            };
            if !set.remove(&target) {
                return Err(FriendError::NotBlocked);
            }
            if set.is_empty() {
                state.blocks.remove(&actor);
            }
            Self::record(&mut state, "friend unblocked".to_owned());
            Ok(())
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    #[must_use]
    pub fn is_blocked(&self, actor: PlayerId, target: PlayerId) -> bool {
        Self::blocked_between(&self.lock(), actor, target)
    }

    #[must_use]
    pub fn blocked_players(&self, player: PlayerId) -> Vec<PlayerId> {
        self.lock()
            .blocks
            .get(&player)
            .map(|set| set.iter().copied().collect())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn take_notifications(&self, player: PlayerId) -> Vec<String> {
        self.lock()
            .notifications
            .remove(&player)
            .map(|queue| queue.into_iter().collect())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn friends_of(&self, player: PlayerId) -> Vec<PlayerId> {
        self.lock()
            .friends
            .get(&player)
            .map(|set| set.iter().copied().collect())
            .unwrap_or_default()
    }

    pub fn set_online(&self, player: PlayerId, online: bool) {
        let mut state = self.lock();
        if online {
            state.online.insert(player);
        } else {
            state.online.remove(&player);
        }
        state.revision = state.revision.saturating_add(1);
    }

    #[must_use]
    pub fn is_online(&self, player: PlayerId) -> bool {
        self.lock().online.contains(&player)
    }

    #[must_use]
    pub fn friend_statuses(&self, player: PlayerId) -> Vec<FriendStatus> {
        let state = self.lock();
        state
            .friends
            .get(&player)
            .map(|set| {
                set.iter()
                    .map(|friend| FriendStatus {
                        player: *friend,
                        online: state.online.contains(friend),
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Validates friendship, blocks, online state and teleport cooldown.
    pub fn prepare_teleport(&self, actor: PlayerId, target: PlayerId) -> Result<(), FriendError> {
        if actor == target {
            return Err(FriendError::SelfAction);
        }
        let now = (self.clock)();
        let outcome = (|| {
            let mut state = self.lock();
            if Self::blocked_between(&state, actor, target) {
                return Err(FriendError::Blocked);
            }
            let is_friend = state
                .friends
                .get(&actor)
                .is_some_and(|set| set.contains(&target));
            if !is_friend {
                return Err(FriendError::NotFriends);
            }
            if !state.online.contains(&target) {
                return Err(FriendError::FriendOffline);
            }
            let cooldown = state.config.tp_cooldown_ms;
            let key = (actor, target);
            if let Some(last) = state.last_tp.get(&key).copied() {
                let elapsed = now.saturating_sub(last);
                if elapsed < cooldown {
                    return Err(FriendError::Cooldown {
                        wait_ms: cooldown - elapsed,
                    });
                }
            }
            state.last_tp.insert(key, now);
            state.teleports = state.teleports.saturating_add(1);
            Self::record(&mut state, "friend teleport used".to_owned());
            Ok(())
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    #[must_use]
    pub fn panel_snapshot(&self) -> FriendsPanelSnapshot {
        let state = self.lock();
        let friendships: usize = state.friends.values().map(BTreeSet::len).sum::<usize>() / 2;
        let pending_requests: usize = state.incoming.values().map(BTreeSet::len).sum();
        let blocked_players: usize = state.blocks.values().map(BTreeSet::len).sum();
        let pending_notifications: usize = state.notifications.values().map(VecDeque::len).sum();
        FriendsPanelSnapshot {
            plugin: PLUGIN_NAME.to_owned(),
            players_with_friends: state.friends.len(),
            friendships,
            pending_requests,
            online_players: state.online.len(),
            requests_sent: state.requests_sent,
            requests_accepted: state.requests_accepted,
            teleports: state.teleports,
            tp_cooldown_ms: state.config.tp_cooldown_ms,
            blocked_players,
            pending_notifications,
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
        let lines: Vec<String> = if state.recent.is_empty() {
            vec!["no friend activity yet".to_owned()]
        } else {
            state.recent.iter().cloned().collect()
        };
        PanelDescriptor::new(PLUGIN_NAME, Component::text("Sunrise Friends"))
            .with_revision(state.revision)
            .with_widgets(vec![
                PanelWidget::metric("players_with_friends", snapshot.players_with_friends as f64),
                PanelWidget::metric("friendships", snapshot.friendships as f64),
                PanelWidget::metric("pending_requests", snapshot.pending_requests as f64),
                PanelWidget::metric("online_players", snapshot.online_players as f64),
                PanelWidget::metric("teleports", snapshot.teleports as f64),
                PanelWidget::log(lines),
            ])
    }
}

impl Default for FriendService {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FriendsPanelSnapshot {
    pub plugin: String,
    pub players_with_friends: usize,
    pub friendships: usize,
    pub pending_requests: usize,
    pub online_players: usize,
    pub requests_sent: u64,
    pub requests_accepted: u64,
    pub teleports: u64,
    pub tp_cooldown_ms: u64,
    pub blocked_players: usize,
    pub pending_notifications: usize,
}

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

pub struct SunriseFriendsPlugin {
    meta: PluginMeta,
    service: Arc<FriendService>,
}

impl SunriseFriendsPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self::with_service(Arc::new(FriendService::new()))
    }

    #[must_use]
    pub fn with_service(service: Arc<FriendService>) -> Self {
        Self {
            meta: plugin_meta(),
            service,
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<FriendService> {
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

impl Default for SunriseFriendsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

fn register_commands(ctx: &mut PluginContext<'_>, service: Arc<FriendService>) -> SdkResult<()> {
    let target =
        ArgSpec::required("player").with_type(sunrise_plugin_sdk::brigadier::ArgumentType::Word);
    ctx.register_command(
        CommandSpec::new(COMMAND_NAME)
            .description("Friend requests, listing and teleports")
            .usage("/friend <subcommand:choice>")
            .subcommand(CommandSpec::new("add").arg(target.clone()))
            .subcommand(CommandSpec::new("accept").arg(target.clone()))
            .subcommand(CommandSpec::new("remove").arg(target.clone()))
            .subcommand(CommandSpec::new("decline").arg(target.clone()))
            .subcommand(CommandSpec::new("cancel").arg(target.clone()))
            .subcommand(CommandSpec::new("block").arg(target.clone()))
            .subcommand(CommandSpec::new("unblock").arg(target.clone()))
            .subcommand(CommandSpec::new("list"))
            .subcommand(CommandSpec::new("tp").arg(target))
            .subcommand(CommandSpec::new("reload")),
        Box::new(move |command_ctx, server, sink| {
            handle_friend_command(&service, command_ctx, server, sink)
        }),
    )?;
    Ok(())
}

fn resolve_player(
    server: &dyn sunrise_plugin_sdk::prelude::ServerContext,
    raw: &str,
) -> Option<PlayerId> {
    server
        .player_by_name(raw)
        .or_else(|| server.offline_player_by_name(raw).map(|player| player.id()))
}

fn handle_friend_command(
    service: &FriendService,
    ctx: &CommandContext<'_>,
    server: &mut dyn sunrise_plugin_sdk::prelude::ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(sub) = ctx.args.first().map(String::as_str) else {
        let usage = "[Friends] Usage: /friend <add|accept|decline|cancel|remove|block|unblock|list|tp|reload>";
        sink.send_message(usage);
        return CommandResult::Usage(usage.to_owned());
    };
    let Some(player) = ctx.actor.player_id() else {
        let message = format!("{FRIEND_PREFIX} Player-only command.");
        sink.send_message(&message);
        return CommandResult::Error(message);
    };
    let respond = |sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
                   result: Result<String, FriendError>|
     -> CommandResult {
        match result {
            Ok(message) => {
                let full = format!("{FRIEND_PREFIX} {message}");
                sink.send_message(&full);
                CommandResult::Ok(Some(full))
            }
            Err(err) => {
                let full = format!("{FRIEND_PREFIX} {err}");
                sink.send_message(&full);
                CommandResult::Error(full)
            }
        }
    };
    match sub {
        "list" => {
            let statuses = service.friend_statuses(player);
            if statuses.is_empty() {
                let full = format!("{FRIEND_PREFIX} You have no friends yet.");
                sink.send_message(&full);
                return CommandResult::Ok(Some(full));
            }
            let line = statuses
                .into_iter()
                .map(|status| {
                    format!(
                        "{} ({})",
                        status.player,
                        if status.online { "online" } else { "offline" }
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            let full = format!("{FRIEND_PREFIX} Friends: {line}");
            sink.send_message(&full);
            CommandResult::Ok(Some(full))
        }
        "reload" => {
            let store =
                sunrise_plugin_sdk::config::ScopedConfigStore::new(server.config(), PLUGIN_NAME);
            match service.reload_config(&store) {
                Ok(config) => {
                    let message = format!(
                        "Reloaded config: tp_cooldown_ms={} notify_on_request={} notify_on_join={}",
                        config.tp_cooldown_ms, config.notify_on_request, config.notify_on_join
                    );
                    let full = format!("{FRIEND_PREFIX} {message}");
                    sink.send_message(&full);
                    CommandResult::Ok(Some(full))
                }
                Err(err) => {
                    let full = format!("{FRIEND_PREFIX} Reload failed: {err}");
                    sink.send_message(&full);
                    CommandResult::Error(full)
                }
            }
        }
        "add" | "accept" | "decline" | "cancel" | "remove" | "block" | "unblock" | "tp" => {
            let Some(raw) = ctx.args.get(1) else {
                return CommandResult::Usage(format!("/friend {sub} <player:word>"));
            };
            let Some(target) = resolve_player(server, raw) else {
                let full = format!("{FRIEND_PREFIX} Player '{raw}' was not found.");
                sink.send_message(&full);
                return CommandResult::Error(full);
            };
            match sub {
                "add" => respond(
                    sink,
                    service
                        .send_request(player, target)
                        .map(|()| format!("Friend request sent to {raw}.")),
                ),
                "accept" => respond(
                    sink,
                    service
                        .accept_request(player, target)
                        .map(|()| format!("You are now friends with {raw}.")),
                ),
                "decline" => respond(
                    sink,
                    service
                        .decline_request(player, target)
                        .map(|()| format!("Declined friend request from {raw}.")),
                ),
                "cancel" => respond(
                    sink,
                    service
                        .cancel_request(player, target)
                        .map(|()| format!("Cancelled friend request to {raw}.")),
                ),
                "remove" => respond(
                    sink,
                    service
                        .remove_friend(player, target)
                        .map(|()| format!("Removed {raw} from your friends.")),
                ),
                "block" => respond(
                    sink,
                    service
                        .block(player, target)
                        .map(|()| format!("Blocked {raw}.")),
                ),
                "unblock" => respond(
                    sink,
                    service
                        .unblock(player, target)
                        .map(|()| format!("Unblocked {raw}.")),
                ),
                _ => {
                    if let Err(err) = service.prepare_teleport(player, target) {
                        return respond(sink, Err(err));
                    }
                    let mut destination = None;
                    server.with_player(target, &mut |friend| {
                        destination = Some(friend.location());
                    });
                    let Some(destination) = destination else {
                        return respond(sink, Err(FriendError::FriendOffline));
                    };
                    match server.with_player(player, &mut |self_player| {
                        let _ = self_player.teleport(destination.clone());
                    }) {
                        true => respond(sink, Ok(format!("Teleported to {raw}."))),
                        false => respond(sink, Err(FriendError::FriendOffline)),
                    }
                }
            }
        }
        other => {
            let full = format!("{FRIEND_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&full);
            CommandResult::Usage(full)
        }
    }
}

fn register_events(ctx: &mut PluginContext<'_>, service: Arc<FriendService>) {
    let join_service = Arc::clone(&service);
    ctx.subscribe::<PlayerJoinEvent>(EventPriority::Normal, move |event, server| {
        join_service.set_online(event.player, true);
        let notifications = join_service.take_notifications(event.player);
        if !notifications.is_empty() {
            let lines: Vec<String> = notifications
                .into_iter()
                .map(|line| format!("{FRIEND_PREFIX} {line}"))
                .collect();
            let _ = server.with_player(event.player, &mut |target| {
                for line in &lines {
                    target.send_component(&Component::text(line.clone()));
                }
            });
        }
        if join_service.config().notify_on_join {
            let name = server
                .online_players()
                .into_iter()
                .find(|player| player.id == event.player)
                .map(|player| player.name)
                .unwrap_or_else(|| event.player.to_string());
            let note = format!("{FRIEND_PREFIX} Your friend {name} is now online.");
            for friend in join_service.friends_of(event.player) {
                if join_service.is_online(friend) {
                    let _ = server.with_player(friend, &mut |target| {
                        target.send_component(&Component::text(note.clone()));
                    });
                }
            }
        }
    });
    let quit_service = Arc::clone(&service);
    ctx.subscribe::<PlayerQuitEvent>(EventPriority::Normal, move |event, _server| {
        quit_service.set_online(event.player, false);
    });
}

impl Plugin for SunriseFriendsPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let config_result = {
            let store = ctx.config();
            let loaded = load_config(&store);
            if !store.exists(CONFIG_PATH) {
                let config = FriendsConfig::default().normalized();
                save_config(&store, &config)?;
                Ok(config)
            } else {
                loaded
            }
        };
        match config_result {
            Ok(config) => self.service.replace_config(config),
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
        register_events(ctx, Arc::clone(&self.service));
        register_commands(ctx, Arc::clone(&self.service))?;
        ctx.register_service(Arc::clone(&self.service))?;
        ctx.logger().info(PLUGIN_NAME, "enabled");
        Ok(())
    }

    fn on_disable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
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
    use std::sync::atomic::{AtomicU64, Ordering};
    use sunrise_plugin_sdk::live_host::LiveServerHost;
    use sunrise_plugin_sdk::manager::{PluginManager, PluginState};

    fn ok<T, E: fmt::Display>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("unexpected error: {err}"),
        }
    }

    #[test]
    fn request_accept_remove_flow() {
        let service = FriendService::new();
        let alice = PlayerId::new(1);
        let bob = PlayerId::new(2);
        assert_eq!(
            service.send_request(alice, alice),
            Err(FriendError::SelfAction)
        );
        ok(service.send_request(alice, bob));
        assert_eq!(
            service.send_request(alice, bob),
            Err(FriendError::RequestAlreadySent)
        );
        ok(service.accept_request(bob, alice));
        assert_eq!(service.friends_of(alice), vec![bob]);
        assert_eq!(service.friends_of(bob), vec![alice]);
        assert_eq!(
            service.send_request(alice, bob),
            Err(FriendError::AlreadyFriends)
        );
        ok(service.remove_friend(alice, bob));
        assert!(service.friends_of(alice).is_empty());
        assert_eq!(
            service.remove_friend(alice, bob),
            Err(FriendError::NotFriends)
        );
    }

    #[test]
    fn online_status_and_teleport_cooldown() {
        let now = Arc::new(AtomicU64::new(10_000));
        let clock_now = Arc::clone(&now);
        let service =
            FriendService::with_clock(Arc::new(move || clock_now.load(Ordering::SeqCst)), 5_000);
        let alice = PlayerId::new(1);
        let bob = PlayerId::new(2);
        ok(service.send_request(alice, bob));
        ok(service.accept_request(bob, alice));
        assert_eq!(
            service.prepare_teleport(alice, bob),
            Err(FriendError::FriendOffline)
        );
        service.set_online(bob, true);
        let statuses = service.friend_statuses(alice);
        assert_eq!(statuses.len(), 1);
        assert!(statuses[0].online);
        ok(service.prepare_teleport(alice, bob));
        assert_eq!(
            service.prepare_teleport(alice, bob),
            Err(FriendError::Cooldown { wait_ms: 5_000 })
        );
        now.store(15_000, Ordering::SeqCst);
        ok(service.prepare_teleport(alice, bob));
        assert_eq!(service.panel_snapshot().teleports, 2);
    }

    #[test]
    fn snapshot_is_valid_json() {
        let service = FriendService::new();
        let json = service.panel_snapshot_json();
        let value: serde_json::Value = ok(serde_json::from_str(&json));
        assert_eq!(value["plugin"], PLUGIN_NAME);
        assert_eq!(value["friendships"], 0);
        assert_eq!(value["tp_cooldown_ms"], DEFAULT_TP_COOLDOWN_MS);
    }

    #[test]
    fn enable_disable_round_trip() {
        let mut host = LiveServerHost::new();
        let mut manager = PluginManager::new();
        assert!(
            manager
                .register(Box::new(SunriseFriendsPlugin::new()))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
    }

    #[test]
    fn decline_cancel_block_and_notifications() {
        let service = FriendService::new();
        let alice = PlayerId::new(1);
        let bob = PlayerId::new(2);
        ok(service.send_request(alice, bob));
        assert_eq!(service.take_notifications(bob).len(), 1);
        ok(service.decline_request(bob, alice));
        assert_eq!(
            service.decline_request(bob, alice),
            Err(FriendError::NoRequest)
        );
        ok(service.send_request(alice, bob));
        ok(service.cancel_request(alice, bob));
        assert_eq!(
            service.cancel_request(alice, bob),
            Err(FriendError::NoRequest)
        );
        ok(service.send_request(alice, bob));
        ok(service.accept_request(bob, alice));
        ok(service.block(alice, bob));
        assert!(service.friends_of(alice).is_empty());
        assert_eq!(service.send_request(bob, alice), Err(FriendError::Blocked));
        assert_eq!(
            service.prepare_teleport(alice, bob),
            Err(FriendError::Blocked)
        );
        ok(service.unblock(alice, bob));
        assert_eq!(service.unblock(alice, bob), Err(FriendError::NotBlocked));
    }

    #[test]
    fn crash_restart_restores_friends_blocks_and_cooldown() {
        let dir =
            std::env::temp_dir().join(format!("sunrise-friends-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ok(std::fs::create_dir_all(&dir));
        let now = Arc::new(AtomicU64::new(10_000));
        let clock_now = Arc::clone(&now);
        let service =
            FriendService::with_clock(Arc::new(move || clock_now.load(Ordering::SeqCst)), 5_000);
        service.set_data_dir(dir.clone());
        let alice = PlayerId::new(1);
        let bob = PlayerId::new(2);
        let carol = PlayerId::new(3);
        ok(service.send_request(alice, bob));
        ok(service.accept_request(bob, alice));
        ok(service.block(alice, carol));
        service.set_online(bob, true);
        ok(service.prepare_teleport(alice, bob));
        ok(service.persist_state());

        let restarted = FriendService::with_clock(Arc::new(|| 10_000), 5_000);
        restarted.set_data_dir(dir.clone());
        assert!(ok(restarted.load_state()));
        assert_eq!(restarted.friends_of(alice), vec![bob]);
        assert!(restarted.is_blocked(alice, carol));
        restarted.set_online(bob, true);
        assert_eq!(
            restarted.prepare_teleport(alice, bob),
            Err(FriendError::Cooldown { wait_ms: 5_000 })
        );

        let store = sunrise_plugin_sdk::config::MemoryConfigStore::new();
        let config = FriendsConfig {
            tp_cooldown_ms: 1_500,
            notify_on_request: false,
            notify_on_join: false,
        };
        ok(save_config(&store, &config));
        assert_eq!(ok(load_config(&store)), config);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
