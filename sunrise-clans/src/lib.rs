#![forbid(unsafe_code)]
//! `sunrise-clans`: clans with roles, clan chat, diplomacy and a shared bank.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::brigadier::ArgumentType;
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::error::SdkResult;
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext};

pub const PLUGIN_NAME: &str = "sunrise-clans";
pub const COMMAND_NAME: &str = "clan";
pub const CLAN_PREFIX: &str = "[Clans]";
const MAX_CLAN_NAME_LEN: usize = 24;
const MAX_CHAT_LEN: usize = 256;
const MAX_RECENT: usize = 20;
const MAX_BANK: u64 = 1_000_000_000_000;

#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Leader,
    Officer,
    Member,
}

impl Role {
    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        match token.trim().to_ascii_lowercase().as_str() {
            "leader" => Some(Self::Leader),
            "officer" => Some(Self::Officer),
            "member" => Some(Self::Member),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Leader => "leader",
            Self::Officer => "officer",
            Self::Member => "member",
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Relation {
    Ally,
    Rival,
    Neutral,
}

impl Relation {
    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        match token.trim().to_ascii_lowercase().as_str() {
            "ally" => Some(Self::Ally),
            "rival" => Some(Self::Rival),
            "neutral" => Some(Self::Neutral),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClanError {
    InvalidName,
    NameTaken,
    AlreadyInClan,
    NotInClan,
    ClanNotFound,
    NotLeader,
    NotOfficer,
    TargetNotInClan,
    CannotTargetLeader,
    InvalidAmount,
    InsufficientBank,
    EmptyMessage,
    MessageTooLong,
    InvalidRole,
    SelfRelation,
}

impl fmt::Display for ClanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName => {
                f.write_str("clan name must be 3-24 letters, digits or underscores")
            }
            Self::NameTaken => f.write_str("clan name is already taken"),
            Self::AlreadyInClan => f.write_str("you are already in a clan"),
            Self::NotInClan => f.write_str("you are not in a clan"),
            Self::ClanNotFound => f.write_str("clan not found"),
            Self::NotLeader => f.write_str("only the clan leader can do that"),
            Self::NotOfficer => f.write_str("only leaders and officers can do that"),
            Self::TargetNotInClan => f.write_str("target player is not in your clan"),
            Self::CannotTargetLeader => f.write_str("the clan leader cannot be changed"),
            Self::InvalidAmount => f.write_str("amount must be positive"),
            Self::InsufficientBank => f.write_str("clan bank has insufficient funds"),
            Self::EmptyMessage => f.write_str("clan chat message cannot be empty"),
            Self::MessageTooLong => f.write_str("clan chat message is too long"),
            Self::InvalidRole => f.write_str("role must be leader, officer or member"),
            Self::SelfRelation => f.write_str("a clan cannot set a relation with itself"),
        }
    }
}

impl std::error::Error for ClanError {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClanView {
    pub name: String,
    pub leader: PlayerId,
    pub members: BTreeMap<PlayerId, Role>,
    pub allies: BTreeSet<String>,
    pub rivals: BTreeSet<String>,
    pub bank: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Clan {
    leader: PlayerId,
    members: BTreeMap<PlayerId, Role>,
    allies: BTreeSet<String>,
    rivals: BTreeSet<String>,
    bank: u64,
}

impl Clan {
    fn is_officer(&self, player: PlayerId) -> bool {
        self.leader == player
            || self
                .members
                .get(&player)
                .is_some_and(|role| matches!(role, Role::Leader | Role::Officer))
    }
}

struct ServiceState {
    clans: BTreeMap<String, Clan>,
    player_clans: BTreeMap<PlayerId, String>,
    recent: VecDeque<String>,
    chat_messages: u64,
    total_deposits: u64,
    revision: u64,
}

pub struct ClanService {
    state: Mutex<ServiceState>,
}

impl ClanService {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(ServiceState {
                clans: BTreeMap::new(),
                player_clans: BTreeMap::new(),
                recent: VecDeque::new(),
                chat_messages: 0,
                total_deposits: 0,
                revision: 0,
            }),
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

    fn normalize_name(raw: &str) -> Result<String, ClanError> {
        let trimmed = raw.trim();
        if !(3..=MAX_CLAN_NAME_LEN).contains(&trimmed.len())
            || !trimmed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(ClanError::InvalidName);
        }
        Ok(trimmed.to_ascii_lowercase())
    }

    pub fn create_clan(&self, leader: PlayerId, name: &str) -> Result<ClanView, ClanError> {
        let key = Self::normalize_name(name)?;
        let mut state = self.lock();
        if state.player_clans.contains_key(&leader) {
            return Err(ClanError::AlreadyInClan);
        }
        if state.clans.contains_key(&key) {
            return Err(ClanError::NameTaken);
        }
        let mut members = BTreeMap::new();
        members.insert(leader, Role::Leader);
        let clan = Clan {
            leader,
            members,
            allies: BTreeSet::new(),
            rivals: BTreeSet::new(),
            bank: 0,
        };
        state.player_clans.insert(leader, key.clone());
        state.clans.insert(key.clone(), clan);
        Self::record(&mut state, format!("clan created: {key}"));
        Ok(Self::view(&state, &key))
    }

    fn view(state: &ServiceState, key: &str) -> ClanView {
        let clan = &state.clans[key];
        let members = clan
            .members
            .iter()
            .map(|(player, role)| {
                let role = if *player == clan.leader {
                    Role::Leader
                } else {
                    *role
                };
                (*player, role)
            })
            .collect();
        ClanView {
            name: key.to_owned(),
            leader: clan.leader,
            members,
            allies: clan.allies.clone(),
            rivals: clan.rivals.clone(),
            bank: clan.bank,
        }
    }

    pub fn disband(&self, actor: PlayerId) -> Result<String, ClanError> {
        let mut state = self.lock();
        let Some(key) = state.player_clans.get(&actor).cloned() else {
            return Err(ClanError::NotInClan);
        };
        if state.clans[&key].leader != actor {
            return Err(ClanError::NotLeader);
        }
        let removed = state.clans.remove(&key).ok_or(ClanError::ClanNotFound)?;
        for member in removed.members.keys() {
            state.player_clans.remove(member);
        }
        for other in state.clans.values_mut() {
            other.allies.remove(&key);
            other.rivals.remove(&key);
        }
        Self::record(&mut state, format!("clan disbanded: {key}"));
        Ok(key)
    }

    pub fn add_member(&self, actor: PlayerId, target: PlayerId) -> Result<String, ClanError> {
        let mut state = self.lock();
        let Some(key) = state.player_clans.get(&actor).cloned() else {
            return Err(ClanError::NotInClan);
        };
        if !state.clans[&key].is_officer(actor) {
            return Err(ClanError::NotOfficer);
        }
        if state.player_clans.contains_key(&target) {
            return Err(ClanError::AlreadyInClan);
        }
        if let Some(clan) = state.clans.get_mut(&key) {
            clan.members.insert(target, Role::Member);
        }
        state.player_clans.insert(target, key.clone());
        Self::record(&mut state, format!("member added to {key}"));
        Ok(key)
    }

    pub fn set_role(&self, actor: PlayerId, target: PlayerId, role: Role) -> Result<(), ClanError> {
        if role == Role::Leader {
            return Err(ClanError::InvalidRole);
        }
        let mut state = self.lock();
        let Some(key) = state.player_clans.get(&actor).cloned() else {
            return Err(ClanError::NotInClan);
        };
        let Some(clan) = state.clans.get_mut(&key) else {
            return Err(ClanError::ClanNotFound);
        };
        if clan.leader != actor {
            return Err(ClanError::NotLeader);
        }
        if target == clan.leader {
            return Err(ClanError::CannotTargetLeader);
        }
        if !clan.members.contains_key(&target) {
            return Err(ClanError::TargetNotInClan);
        }
        clan.members.insert(target, role);
        Self::record(&mut state, format!("role changed in {key}"));
        Ok(())
    }

    pub fn clan_of(&self, player: PlayerId) -> Option<String> {
        self.lock().player_clans.get(&player).cloned()
    }

    pub fn clan_info(&self, name: &str) -> Option<ClanView> {
        let key = name.trim().to_ascii_lowercase();
        let state = self.lock();
        state
            .clans
            .contains_key(&key)
            .then(|| Self::view(&state, &key))
    }

    pub fn send_clan_chat(
        &self,
        sender: PlayerId,
        sender_name: &str,
        message: &str,
    ) -> Result<(String, Vec<PlayerId>), ClanError> {
        let trimmed = message.trim();
        if trimmed.is_empty() {
            return Err(ClanError::EmptyMessage);
        }
        if trimmed.chars().count() > MAX_CHAT_LEN {
            return Err(ClanError::MessageTooLong);
        }
        let mut state = self.lock();
        let Some(key) = state.player_clans.get(&sender).cloned() else {
            return Err(ClanError::NotInClan);
        };
        let Some(clan) = state.clans.get(&key) else {
            return Err(ClanError::ClanNotFound);
        };
        let recipients: Vec<PlayerId> = clan.members.keys().copied().collect();
        state.chat_messages = state.chat_messages.saturating_add(1);
        let line = format!("[Clan:{key}] {sender_name}: {trimmed}");
        Self::record(&mut state, format!("clan chat in {key}"));
        Ok((line, recipients))
    }

    pub fn set_relation(
        &self,
        actor: PlayerId,
        other_clan: &str,
        relation: Relation,
    ) -> Result<(), ClanError> {
        let other_key = other_clan.trim().to_ascii_lowercase();
        let mut state = self.lock();
        let Some(key) = state.player_clans.get(&actor).cloned() else {
            return Err(ClanError::NotInClan);
        };
        if key == other_key {
            return Err(ClanError::SelfRelation);
        }
        if !state.clans.contains_key(&other_key) {
            return Err(ClanError::ClanNotFound);
        }
        if state.clans[&key].leader != actor {
            return Err(ClanError::NotLeader);
        }
        {
            let own = state.clans.get_mut(&key).ok_or(ClanError::ClanNotFound)?;
            own.allies.remove(&other_key);
            own.rivals.remove(&other_key);
            match relation {
                Relation::Ally => {
                    own.allies.insert(other_key.clone());
                }
                Relation::Rival => {
                    own.rivals.insert(other_key.clone());
                }
                Relation::Neutral => {}
            }
        }
        {
            let other = state
                .clans
                .get_mut(&other_key)
                .ok_or(ClanError::ClanNotFound)?;
            other.allies.remove(&key);
            other.rivals.remove(&key);
            match relation {
                Relation::Ally => {
                    other.allies.insert(key.clone());
                }
                Relation::Rival => {
                    other.rivals.insert(key.clone());
                }
                Relation::Neutral => {}
            }
        }
        Self::record(
            &mut state,
            format!("relation {key} -> {other_key}: {:?}", relation),
        );
        Ok(())
    }

    pub fn deposit(&self, actor: PlayerId, amount: u64) -> Result<u64, ClanError> {
        if amount == 0 {
            return Err(ClanError::InvalidAmount);
        }
        let mut state = self.lock();
        let Some(key) = state.player_clans.get(&actor).cloned() else {
            return Err(ClanError::NotInClan);
        };
        let clan = state.clans.get_mut(&key).ok_or(ClanError::ClanNotFound)?;
        let next = clan
            .bank
            .checked_add(amount)
            .filter(|total| *total <= MAX_BANK)
            .ok_or(ClanError::InvalidAmount)?;
        clan.bank = next;
        state.total_deposits = state.total_deposits.saturating_add(amount);
        Self::record(&mut state, format!("bank deposit in {key}: {amount}"));
        Ok(next)
    }

    pub fn withdraw(&self, actor: PlayerId, amount: u64) -> Result<u64, ClanError> {
        if amount == 0 {
            return Err(ClanError::InvalidAmount);
        }
        let mut state = self.lock();
        let Some(key) = state.player_clans.get(&actor).cloned() else {
            return Err(ClanError::NotInClan);
        };
        let clan = state.clans.get_mut(&key).ok_or(ClanError::ClanNotFound)?;
        if !clan.is_officer(actor) {
            return Err(ClanError::NotOfficer);
        }
        if clan.bank < amount {
            return Err(ClanError::InsufficientBank);
        }
        clan.bank -= amount;
        let remaining = clan.bank;
        Self::record(&mut state, format!("bank withdrawal in {key}: {amount}"));
        Ok(remaining)
    }

    #[must_use]
    pub fn clan_count(&self) -> usize {
        self.lock().clans.len()
    }

    #[must_use]
    pub fn panel_snapshot(&self) -> ClansPanelSnapshot {
        let state = self.lock();
        let total_bank = state.clans.values().map(|clan| clan.bank).sum();
        let alliances: usize = state
            .clans
            .values()
            .map(|clan| clan.allies.len())
            .sum::<usize>()
            / 2;
        let rivalries: usize = state
            .clans
            .values()
            .map(|clan| clan.rivals.len())
            .sum::<usize>()
            / 2;
        ClansPanelSnapshot {
            plugin: PLUGIN_NAME.to_owned(),
            clans: state.clans.len(),
            players_in_clans: state.player_clans.len(),
            total_bank,
            alliances,
            rivalries,
            chat_messages: state.chat_messages,
            total_deposits: state.total_deposits,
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
            vec!["no clan activity yet".to_owned()]
        } else {
            state.recent.iter().cloned().collect()
        };
        PanelDescriptor::new(PLUGIN_NAME, Component::text("Sunrise Clans"))
            .with_revision(state.revision)
            .with_widgets(vec![
                PanelWidget::metric("clans", snapshot.clans as f64),
                PanelWidget::metric("players_in_clans", snapshot.players_in_clans as f64),
                PanelWidget::metric("total_bank", snapshot.total_bank as f64),
                PanelWidget::metric("chat_messages", snapshot.chat_messages as f64),
                PanelWidget::log(lines),
            ])
    }
}

impl Default for ClanService {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ClansPanelSnapshot {
    pub plugin: String,
    pub clans: usize,
    pub players_in_clans: usize,
    pub total_bank: u64,
    pub alliances: usize,
    pub rivalries: usize,
    pub chat_messages: u64,
    pub total_deposits: u64,
}

pub fn plugin_meta() -> PluginMeta {
    PluginMeta::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION")).with_api_version(ApiVersion::new(8, 0))
}

pub struct SunriseClansPlugin {
    meta: PluginMeta,
    service: Arc<ClanService>,
}

impl SunriseClansPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self::with_service(Arc::new(ClanService::new()))
    }

    #[must_use]
    pub fn with_service(service: Arc<ClanService>) -> Self {
        Self {
            meta: plugin_meta(),
            service,
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<ClanService> {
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

impl Default for SunriseClansPlugin {
    fn default() -> Self {
        Self::new()
    }
}

fn register_commands(ctx: &mut PluginContext<'_>, service: Arc<ClanService>) -> SdkResult<()> {
    ctx.register_command(
        CommandSpec::new(COMMAND_NAME)
            .description("Clan management, chat, diplomacy and bank commands")
            .usage("/clan <subcommand:choice>")
            .subcommand(
                CommandSpec::new("create")
                    .arg(ArgSpec::required("name").with_type(ArgumentType::Word)),
            )
            .subcommand(CommandSpec::new("disband"))
            .subcommand(
                CommandSpec::new("add")
                    .arg(ArgSpec::required("player").with_type(ArgumentType::Word)),
            )
            .subcommand(
                CommandSpec::new("role")
                    .arg(ArgSpec::required("player").with_type(ArgumentType::Word))
                    .arg(
                        ArgSpec::required("role")
                            .with_type(ArgumentType::Word)
                            .with_suggestions(["officer", "member"]),
                    ),
            )
            .subcommand(
                CommandSpec::new("chat")
                    .arg(ArgSpec::required("message").with_type(ArgumentType::GreedyString)),
            )
            .subcommand(
                CommandSpec::new("ally")
                    .arg(ArgSpec::required("clan").with_type(ArgumentType::Word)),
            )
            .subcommand(
                CommandSpec::new("rival")
                    .arg(ArgSpec::required("clan").with_type(ArgumentType::Word)),
            )
            .subcommand(
                CommandSpec::new("neutral")
                    .arg(ArgSpec::required("clan").with_type(ArgumentType::Word)),
            )
            .subcommand(CommandSpec::new("bank"))
            .subcommand(
                CommandSpec::new("deposit").arg(ArgSpec::required("amount").with_type(
                    ArgumentType::Integer {
                        min: 1,
                        max: i32::MAX,
                    },
                )),
            )
            .subcommand(
                CommandSpec::new("withdraw").arg(ArgSpec::required("amount").with_type(
                    ArgumentType::Integer {
                        min: 1,
                        max: i32::MAX,
                    },
                )),
            ),
        Box::new(move |command_ctx, server, sink| {
            handle_clan_command(&service, command_ctx, server, sink)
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

fn handle_clan_command(
    service: &ClanService,
    ctx: &CommandContext<'_>,
    server: &mut dyn sunrise_plugin_sdk::prelude::ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(sub) = ctx.args.first().map(String::as_str) else {
        let usage = "[Clans] Usage: /clan <create|disband|add|role|chat|ally|rival|neutral|bank|deposit|withdraw>";
        sink.send_message(usage);
        return CommandResult::Usage(usage.to_owned());
    };
    let reply = |sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
                 result: Result<String, ClanError>|
     -> CommandResult {
        match result {
            Ok(message) => {
                let full = format!("{CLAN_PREFIX} {message}");
                sink.send_message(&full);
                CommandResult::Ok(Some(full))
            }
            Err(err) => {
                let full = format!("{CLAN_PREFIX} {err}");
                sink.send_message(&full);
                CommandResult::Error(full)
            }
        }
    };
    let Some(player) = ctx.actor.player_id() else {
        let message = format!("{CLAN_PREFIX} Player-only command.");
        sink.send_message(&message);
        return CommandResult::Error(message);
    };
    match sub {
        "create" => {
            let Some(name) = ctx.args.get(1) else {
                return CommandResult::Usage("/clan create <name:word>".to_owned());
            };
            let result = service
                .create_clan(player, name)
                .map(|view| format!("Clan '{}' created.", view.name));
            reply(sink, result)
        }
        "disband" => reply(
            sink,
            service
                .disband(player)
                .map(|name| format!("Clan '{name}' disbanded.")),
        ),
        "add" => {
            let Some(raw) = ctx.args.get(1) else {
                return CommandResult::Usage("/clan add <player:word>".to_owned());
            };
            let Some(target) = resolve_player(server, raw) else {
                return reply(sink, Err(ClanError::TargetNotInClan));
            };
            reply(
                sink,
                service
                    .add_member(player, target)
                    .map(|name| format!("Added player to clan '{name}'.")),
            )
        }
        "role" => {
            let (Some(raw), Some(role_token)) = (ctx.args.get(1), ctx.args.get(2)) else {
                return CommandResult::Usage(
                    "/clan role <player:word> <officer|member>".to_owned(),
                );
            };
            let Some(role) = Role::parse(role_token) else {
                return reply(sink, Err(ClanError::InvalidRole));
            };
            let Some(target) = resolve_player(server, raw) else {
                return reply(sink, Err(ClanError::TargetNotInClan));
            };
            reply(
                sink,
                service
                    .set_role(player, target, role)
                    .map(|()| format!("Role set to {}.", role.as_str())),
            )
        }
        "chat" => {
            let message = ctx
                .args
                .iter()
                .skip(1)
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            match service.send_clan_chat(player, ctx.actor.name(), &message) {
                Ok((line, recipients)) => {
                    for member in recipients {
                        let _ = server.with_player(member, &mut |target| {
                            target.send_component(&Component::text(line.clone()));
                        });
                    }
                    CommandResult::Ok(None)
                }
                Err(err) => reply(sink, Err(err)),
            }
        }
        "ally" | "rival" | "neutral" => {
            let Some(other) = ctx.args.get(1) else {
                return CommandResult::Usage("/clan <ally|rival|neutral> <clan:word>".to_owned());
            };
            let relation = match sub {
                "ally" => Relation::Ally,
                "rival" => Relation::Rival,
                _ => Relation::Neutral,
            };
            reply(
                sink,
                service
                    .set_relation(player, other, relation)
                    .map(|()| format!("Relation updated with {}.", other.to_ascii_lowercase())),
            )
        }
        "bank" => match service.clan_of(player) {
            Some(name) => match service.clan_info(&name) {
                Some(view) => reply(
                    sink,
                    Ok(format!("Clan '{}' bank: {}", view.name, view.bank)),
                ),
                None => reply(sink, Err(ClanError::ClanNotFound)),
            },
            None => reply(sink, Err(ClanError::NotInClan)),
        },
        "deposit" | "withdraw" => {
            let Some(raw_amount) = ctx.args.get(1) else {
                return CommandResult::Usage(format!("/clan {sub} <amount:int>"));
            };
            let Ok(amount) = raw_amount.parse::<u64>() else {
                return reply(sink, Err(ClanError::InvalidAmount));
            };
            let result = if sub == "deposit" {
                service
                    .deposit(player, amount)
                    .map(|total| format!("Deposited {amount}; clan bank is now {total}."))
            } else {
                service
                    .withdraw(player, amount)
                    .map(|total| format!("Withdrew {amount}; clan bank is now {total}."))
            };
            reply(sink, result)
        }
        other => {
            let usage = format!("{CLAN_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&usage);
            CommandResult::Usage(usage)
        }
    }
}

impl Plugin for SunriseClansPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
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
    use sunrise_plugin_sdk::live_host::LiveServerHost;
    use sunrise_plugin_sdk::manager::{PluginManager, PluginState};

    fn ok<T, E: fmt::Display>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("unexpected error: {err}"),
        }
    }

    #[test]
    fn create_disband_and_roles() {
        let service = ClanService::new();
        let leader = PlayerId::new(1);
        let member = PlayerId::new(2);
        let view = ok(service.create_clan(leader, "Knights_1"));
        assert_eq!(view.name, "knights_1");
        assert_eq!(view.members.get(&leader), Some(&Role::Leader));
        assert_eq!(
            service.create_clan(leader, "Other"),
            Err(ClanError::AlreadyInClan)
        );
        assert_eq!(
            service.create_clan(member, "Knights_1"),
            Err(ClanError::NameTaken)
        );
        assert_eq!(
            service.create_clan(member, "!!"),
            Err(ClanError::InvalidName)
        );
        ok(service.add_member(leader, member));
        ok(service.set_role(leader, member, Role::Officer));
        let info = ok(service.clan_info("knights_1").ok_or("missing"));
        assert_eq!(info.members.get(&member), Some(&Role::Officer));
        assert_eq!(
            service.set_role(member, leader, Role::Member),
            Err(ClanError::NotLeader)
        );
        assert_eq!(service.disband(member), Err(ClanError::NotLeader));
        assert_eq!(ok(service.disband(leader)), "knights_1");
        assert_eq!(service.clan_of(leader), None);
        assert_eq!(service.clan_count(), 0);
    }

    #[test]
    fn clan_chat_and_bank_rules() {
        let service = ClanService::new();
        let leader = PlayerId::new(1);
        let member = PlayerId::new(2);
        ok(service.create_clan(leader, "bankers"));
        ok(service.add_member(leader, member));
        let (line, recipients) = ok(service.send_clan_chat(member, "Bob", "hello clan"));
        assert_eq!(line, "[Clan:bankers] Bob: hello clan");
        assert_eq!(recipients.len(), 2);
        assert_eq!(
            service.send_clan_chat(member, "Bob", "   "),
            Err(ClanError::EmptyMessage)
        );
        assert_eq!(service.deposit(leader, 0), Err(ClanError::InvalidAmount));
        assert_eq!(ok(service.deposit(member, 100)), 100);
        assert_eq!(service.withdraw(member, 10), Err(ClanError::NotOfficer));
        assert_eq!(ok(service.withdraw(leader, 40)), 60);
        assert_eq!(
            service.withdraw(leader, 1_000),
            Err(ClanError::InsufficientBank)
        );
    }

    #[test]
    fn diplomacy_is_symmetric_and_snapshot_is_valid_json() {
        let service = ClanService::new();
        let a = PlayerId::new(1);
        let b = PlayerId::new(2);
        ok(service.create_clan(a, "alpha"));
        ok(service.create_clan(b, "beta"));
        ok(service.set_relation(a, "beta", Relation::Ally));
        let info = ok(service.clan_info("beta").ok_or("missing"));
        assert!(info.allies.contains("alpha"));
        ok(service.set_relation(b, "alpha", Relation::Rival));
        let info = ok(service.clan_info("alpha").ok_or("missing"));
        assert!(info.rivals.contains("beta"));
        assert!(!info.allies.contains("beta"));
        assert_eq!(
            service.set_relation(a, "alpha", Relation::Ally),
            Err(ClanError::SelfRelation)
        );
        let json = service.panel_snapshot_json();
        let value: serde_json::Value = ok(serde_json::from_str(&json));
        assert_eq!(value["plugin"], PLUGIN_NAME);
        assert_eq!(value["clans"], 2);
        assert_eq!(value["rivalries"], 1);
    }

    #[test]
    fn enable_disable_round_trip() {
        let mut host = LiveServerHost::new();
        let mut manager = PluginManager::new();
        assert!(
            manager
                .register(Box::new(SunriseClansPlugin::new()))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
    }
}
