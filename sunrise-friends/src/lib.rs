#![forbid(unsafe_code)]
//! `sunrise-friends`: friend requests, online status and cooldown-limited friend teleports.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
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
const MAX_RECENT: usize = 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FriendError {
    SelfAction,
    AlreadyFriends,
    RequestAlreadySent,
    NoRequest,
    NotFriends,
    FriendOffline,
    Cooldown { wait_ms: u64 },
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
        }
    }
}

impl std::error::Error for FriendError {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FriendStatus {
    pub player: PlayerId,
    pub online: bool,
}

struct ServiceState {
    friends: BTreeMap<PlayerId, BTreeSet<PlayerId>>,
    incoming: BTreeMap<PlayerId, BTreeSet<PlayerId>>,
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
    tp_cooldown_ms: u64,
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
                friends: BTreeMap::new(),
                incoming: BTreeMap::new(),
                online: BTreeSet::new(),
                last_tp: BTreeMap::new(),
                recent: VecDeque::new(),
                requests_sent: 0,
                requests_accepted: 0,
                teleports: 0,
                revision: 0,
            }),
            clock,
            tp_cooldown_ms,
        }
    }

    fn lock(&self) -> MutexGuard<'_, ServiceState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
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
        let mut state = self.lock();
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
        Self::record(&mut state, "friend request sent".to_owned());
        Ok(())
    }

    pub fn accept_request(&self, actor: PlayerId, requester: PlayerId) -> Result<(), FriendError> {
        if actor == requester {
            return Err(FriendError::SelfAction);
        }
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
        state.friends.entry(actor).or_default().insert(requester);
        state.friends.entry(requester).or_default().insert(actor);
        state.requests_accepted = state.requests_accepted.saturating_add(1);
        Self::record(&mut state, "friend request accepted".to_owned());
        Ok(())
    }

    pub fn remove_friend(&self, actor: PlayerId, target: PlayerId) -> Result<(), FriendError> {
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
        }
        Self::record(&mut state, "friend removed".to_owned());
        Ok(())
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

    /// Validates friendship, online state and teleport cooldown, returning remaining wait on error.
    pub fn prepare_teleport(&self, actor: PlayerId, target: PlayerId) -> Result<(), FriendError> {
        if actor == target {
            return Err(FriendError::SelfAction);
        }
        let now = (self.clock)();
        let mut state = self.lock();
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
        let key = (actor, target);
        if let Some(last) = state.last_tp.get(&key).copied() {
            let elapsed = now.saturating_sub(last);
            if elapsed < self.tp_cooldown_ms {
                return Err(FriendError::Cooldown {
                    wait_ms: self.tp_cooldown_ms - elapsed,
                });
            }
        }
        state.last_tp.insert(key, now);
        state.teleports = state.teleports.saturating_add(1);
        Self::record(&mut state, "friend teleport used".to_owned());
        Ok(())
    }

    #[must_use]
    pub fn panel_snapshot(&self) -> FriendsPanelSnapshot {
        let state = self.lock();
        let friendships: usize = state.friends.values().map(BTreeSet::len).sum::<usize>() / 2;
        let pending_requests: usize = state.incoming.values().map(BTreeSet::len).sum();
        FriendsPanelSnapshot {
            plugin: PLUGIN_NAME.to_owned(),
            players_with_friends: state.friends.len(),
            friendships,
            pending_requests,
            online_players: state.online.len(),
            requests_sent: state.requests_sent,
            requests_accepted: state.requests_accepted,
            teleports: state.teleports,
            tp_cooldown_ms: self.tp_cooldown_ms,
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
            .subcommand(CommandSpec::new("list"))
            .subcommand(CommandSpec::new("tp").arg(target)),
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
        let usage = "[Friends] Usage: /friend <add|accept|remove|list|tp> <player:word>";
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
        "add" | "accept" | "remove" | "tp" => {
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
                "remove" => respond(
                    sink,
                    service
                        .remove_friend(player, target)
                        .map(|()| format!("Removed {raw} from your friends.")),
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
    ctx.subscribe::<PlayerJoinEvent>(EventPriority::Normal, move |event, _server| {
        join_service.set_online(event.player, true);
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
}
