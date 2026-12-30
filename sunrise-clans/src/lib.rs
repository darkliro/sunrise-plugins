#![forbid(unsafe_code)]
//! `sunrise-clans`: clans with roles, clan chat, diplomacy and a shared bank.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::brigadier::ArgumentType;
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::config::ConfigStore;
use sunrise_plugin_sdk::error::SdkResult;
use sunrise_plugin_sdk::event::{Cancellable, EventPriority};
use sunrise_plugin_sdk::events::entity::EntityDamageByEntityEvent;
use sunrise_plugin_sdk::events::player::PlayerDeathEvent;
use sunrise_plugin_sdk::identity::{PlayerId, WorldId};
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext};
use sunrise_plugin_sdk::spatial::Location;

pub mod placeholders;

pub const PLUGIN_NAME: &str = "sunrise-clans";
pub const COMMAND_NAME: &str = "clan";
pub const CLAN_PREFIX: &str = "[Clans]";
pub const CONFIG_PATH: &str = "clans.toml";
pub const STATE_FILE: &str = "clans-state.json";
const STATE_VERSION: u32 = 1;
const MAX_CLAN_NAME_LEN: usize = 24;
const MAX_CHAT_LEN: usize = 256;
const MAX_RECENT: usize = 20;
const MAX_BANK: u64 = 1_000_000_000_000;
const KILL_XP: u64 = 100;
const DEATH_XP: u64 = 10;
const DEPOSIT_XP_DIVISOR: u64 = 10;
const MAX_LEVEL_XP_STEP: u64 = 1_000_000;
const ASSIST_WINDOW_MS: u64 = 10_000;

mod storage;
use crate::storage::{atomic_write, confined_read_path, confined_write_path};

pub fn system_clock_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn default_rank_permissions() -> BTreeMap<String, Vec<String>> {
    let all = vec![
        "home".to_owned(),
        "set_home".to_owned(),
        "bank".to_owned(),
        "invite".to_owned(),
        "kick".to_owned(),
    ];
    let mut map = BTreeMap::new();
    map.insert("leader".to_owned(), all.clone());
    map.insert("officer".to_owned(), all);
    map.insert("member".to_owned(), vec!["home".to_owned()]);
    map
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClansConfig {
    pub max_clans: usize,
    pub max_members: usize,
    pub max_bank: u64,
    pub allow_home: bool,
    pub default_friendly_fire: bool,
    pub level_xp_step: u64,
    pub rank_permissions: BTreeMap<String, Vec<String>>,
}

impl Default for ClansConfig {
    fn default() -> Self {
        Self {
            max_clans: 1_000,
            max_members: 50,
            max_bank: MAX_BANK,
            allow_home: true,
            default_friendly_fire: false,
            level_xp_step: 1_000,
            rank_permissions: default_rank_permissions(),
        }
    }
}

impl ClansConfig {
    #[must_use]
    pub fn normalized(mut self) -> Self {
        self.max_clans = self.max_clans.clamp(1, 100_000);
        self.max_members = self.max_members.clamp(1, 1_000);
        self.max_bank = self.max_bank.clamp(1, MAX_BANK);
        self.level_xp_step = self.level_xp_step.clamp(100, MAX_LEVEL_XP_STEP);
        if self.rank_permissions.is_empty() {
            self.rank_permissions = default_rank_permissions();
        }
        for role in ["leader", "officer", "member"] {
            self.rank_permissions.entry(role.to_owned()).or_default();
        }
        self
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RankAction {
    Home,
    SetHome,
    Bank,
    Invite,
    Kick,
}

impl RankAction {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Home => "home",
            Self::SetHome => "set_home",
            Self::Bank => "bank",
            Self::Invite => "invite",
            Self::Kick => "kick",
        }
    }
}

pub fn load_config(store: &dyn ConfigStore) -> SdkResult<ClansConfig> {
    match store.load_raw(CONFIG_PATH)? {
        Some(raw) => toml::from_str::<ClansConfig>(&raw)
            .map(ClansConfig::normalized)
            .map_err(|err| {
                sunrise_plugin_sdk::error::SdkError::ConfigError(format!(
                    "invalid {CONFIG_PATH}: {err}"
                ))
            }),
        None => Ok(ClansConfig::default().normalized()),
    }
}

pub fn save_config(store: &dyn ConfigStore, config: &ClansConfig) -> SdkResult<()> {
    let normalized = config.clone().normalized();
    let raw = toml::to_string(&normalized).map_err(|err| {
        sunrise_plugin_sdk::error::SdkError::ConfigError(format!(
            "failed to render {CONFIG_PATH}: {err}"
        ))
    })?;
    store.save_raw(CONFIG_PATH, &raw)
}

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
    InviteNotFound,
    InvalidTag,
    HomeNotSet,
    HomeDisabled,
    PlayerOffline,
    CannotKickSelf,
    CannotKickLeader,
    InsufficientRank,
    ClanLimitReached,
    ClanFull,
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
            Self::InviteNotFound => f.write_str("no pending clan invite was found"),
            Self::InvalidTag => f.write_str("clan tag must be 1-6 letters or digits"),
            Self::HomeNotSet => f.write_str("clan home is not set"),
            Self::HomeDisabled => f.write_str("clan homes are disabled"),
            Self::PlayerOffline => f.write_str("player must be online"),
            Self::CannotKickSelf => f.write_str("you cannot kick yourself"),
            Self::CannotKickLeader => f.write_str("the clan leader cannot be kicked"),
            Self::InsufficientRank => f.write_str("you do not have permission to do that"),
            Self::ClanLimitReached => f.write_str("server clan limit reached"),
            Self::ClanFull => f.write_str("clan is full"),
        }
    }
}

impl std::error::Error for ClanError {}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClanHome {
    pub world: String,
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub yaw: f32,
    pub pitch: f32,
}

impl ClanHome {
    #[must_use]
    pub fn from_location(location: &Location) -> Self {
        Self {
            world: location.world.as_str().to_owned(),
            x: location.x,
            y: location.y,
            z: location.z,
            yaw: location.yaw,
            pitch: location.pitch,
        }
    }

    pub fn to_location(&self) -> Result<Location, ClanError> {
        let world = WorldId::new(&self.world).map_err(|_| ClanError::HomeNotSet)?;
        Ok(Location::new(
            world, self.x, self.y, self.z, self.yaw, self.pitch,
        ))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClanStats {
    pub deposits: u64,
    pub withdrawals: u64,
    pub chat_messages: u64,
    pub invites_sent: u64,
    pub members_kicked: u64,
    pub kills: u64,
    pub deaths: u64,
}

impl ClanStats {
    #[must_use]
    pub fn kdr(&self) -> f64 {
        if self.deaths == 0 {
            self.kills as f64
        } else {
            self.kills as f64 / self.deaths as f64
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlayerStats {
    pub kills: u64,
    pub deaths: u64,
}

impl PlayerStats {
    #[must_use]
    pub fn kdr(&self) -> f64 {
        if self.deaths == 0 {
            self.kills as f64
        } else {
            self.kills as f64 / self.deaths as f64
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ClanSummary {
    pub name: String,
    pub tag: String,
    pub level: u32,
    pub xp: u64,
    pub bank: u64,
    pub members: usize,
    pub kills: u64,
    pub deaths: u64,
    pub kdr: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ClanLeaderboardEntry {
    pub name: String,
    pub tag: String,
    pub level: u32,
    pub xp: u64,
    pub bank: u64,
    pub kills: u64,
    pub deaths: u64,
    pub kdr: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClanView {
    pub name: String,
    pub leader: PlayerId,
    pub members: BTreeMap<PlayerId, Role>,
    pub allies: BTreeSet<String>,
    pub rivals: BTreeSet<String>,
    pub bank: u64,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub home: Option<ClanHome>,
    #[serde(default)]
    pub stats: ClanStats,
    #[serde(default)]
    pub friendly_fire: bool,
    #[serde(default = "default_level")]
    pub level: u32,
    #[serde(default)]
    pub xp: u64,
}

fn default_level() -> u32 {
    1
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Clan {
    leader: PlayerId,
    members: BTreeMap<PlayerId, Role>,
    allies: BTreeSet<String>,
    rivals: BTreeSet<String>,
    bank: u64,
    #[serde(default)]
    tag: String,
    #[serde(default)]
    home: Option<ClanHome>,
    #[serde(default)]
    stats: ClanStats,
    #[serde(default)]
    friendly_fire: bool,
    #[serde(default = "default_level")]
    level: u32,
    #[serde(default)]
    xp: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredClan {
    name: String,
    leader: PlayerId,
    #[serde(default)]
    members: BTreeMap<PlayerId, Role>,
    #[serde(default)]
    allies: BTreeSet<String>,
    #[serde(default)]
    rivals: BTreeSet<String>,
    #[serde(default)]
    bank: u64,
    #[serde(default)]
    tag: String,
    #[serde(default)]
    home: Option<ClanHome>,
    #[serde(default)]
    stats: ClanStats,
    #[serde(default)]
    friendly_fire: bool,
    #[serde(default = "default_level")]
    level: u32,
    #[serde(default)]
    xp: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct StoredState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    clans: Vec<StoredClan>,
    #[serde(default)]
    invites: BTreeMap<PlayerId, BTreeSet<String>>,
    #[serde(default)]
    recent: Vec<String>,
    #[serde(default)]
    chat_messages: u64,
    #[serde(default)]
    total_deposits: u64,
    #[serde(default)]
    player_stats: BTreeMap<PlayerId, PlayerStats>,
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
    config: ClansConfig,
    clans: BTreeMap<String, Clan>,
    player_clans: BTreeMap<PlayerId, String>,
    invites: BTreeMap<PlayerId, BTreeSet<String>>,
    recent: VecDeque<String>,
    chat_messages: u64,
    total_deposits: u64,
    player_stats: BTreeMap<PlayerId, PlayerStats>,
    last_attacker: BTreeMap<PlayerId, (PlayerId, u64)>,
    revision: u64,
}

pub struct ClanService {
    state: Mutex<ServiceState>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    data_dir: Mutex<Option<PathBuf>>,
    write_lock: Arc<Mutex<()>>,
    last_written_revision: Arc<Mutex<u64>>,
}

impl ClanService {
    #[must_use]
    pub fn new() -> Self {
        Self::with_clock(Arc::new(system_clock_millis))
    }

    #[must_use]
    pub fn with_clock(clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        Self {
            state: Mutex::new(ServiceState {
                config: ClansConfig::default().normalized(),
                clans: BTreeMap::new(),
                player_clans: BTreeMap::new(),
                invites: BTreeMap::new(),
                recent: VecDeque::new(),
                chat_messages: 0,
                total_deposits: 0,
                player_stats: BTreeMap::new(),
                last_attacker: BTreeMap::new(),
                revision: 0,
            }),
            clock,
            data_dir: Mutex::new(None),
            write_lock: Arc::new(Mutex::new(())),
            last_written_revision: Arc::new(Mutex::new(0)),
        }
    }

    fn now(&self) -> u64 {
        (self.clock)()
    }

    pub fn set_data_dir(&self, dir: PathBuf) {
        *self.data_dir.lock().unwrap_or_else(PoisonError::into_inner) = Some(dir);
    }

    #[must_use]
    pub fn config(&self) -> ClansConfig {
        self.lock().config.clone()
    }

    pub fn replace_config(&self, config: ClansConfig) {
        self.lock().config = config.normalized();
    }

    pub fn reload_config(&self, store: &dyn ConfigStore) -> SdkResult<ClansConfig> {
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
        let clans = state
            .clans
            .iter()
            .map(|(name, clan)| StoredClan {
                name: name.clone(),
                leader: clan.leader,
                members: clan.members.clone(),
                allies: clan.allies.clone(),
                rivals: clan.rivals.clone(),
                bank: clan.bank,
                tag: clan.tag.clone(),
                home: clan.home.clone(),
                stats: clan.stats.clone(),
                friendly_fire: clan.friendly_fire,
                level: clan.level,
                xp: clan.xp,
            })
            .collect();
        Some((
            dir,
            state.revision,
            StoredState {
                version: STATE_VERSION,
                clans,
                invites: state.invites.clone(),
                recent: state.recent.iter().cloned().collect(),
                chat_messages: state.chat_messages,
                total_deposits: state.total_deposits,
                player_stats: state.player_stats.clone(),
            },
        ))
    }

    /// Restores clans, members, invites and bank state after a crash or restart.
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
        let mut clans = BTreeMap::new();
        let mut player_clans = BTreeMap::new();
        for entry in stored.clans {
            let key = Self::normalize_name(&entry.name).map_err(|err| err.to_string())?;
            let mut members = entry.members;
            members.insert(entry.leader, Role::Leader);
            for member in members.keys() {
                player_clans.insert(*member, key.clone());
            }
            let clan = Clan {
                leader: entry.leader,
                members,
                allies: entry.allies,
                rivals: entry.rivals,
                bank: entry.bank.min(MAX_BANK),
                tag: entry.tag,
                home: entry.home,
                stats: entry.stats,
                friendly_fire: entry.friendly_fire,
                level: entry.level.max(1),
                xp: entry.xp,
            };
            clans.insert(key, clan);
        }
        let mut invites = stored.invites;
        for invited in invites.values_mut() {
            invited.retain(|name| clans.contains_key(name));
        }
        invites.retain(|_, names| !names.is_empty());
        let mut state = self.lock();
        state.clans = clans;
        state.player_clans = player_clans;
        state.invites = invites;
        state.recent = stored.recent.into_iter().collect();
        state.chat_messages = stored.chat_messages;
        state.total_deposits = stored.total_deposits;
        state.player_stats = stored.player_stats;
        state.revision = state.revision.saturating_add(1);
        Ok(true)
    }

    /// Atomically persists clan state without holding the state mutex.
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

    #[must_use]
    pub fn player_role(&self, actor: PlayerId) -> Option<Role> {
        let state = self.lock();
        let key = state.player_clans.get(&actor)?;
        let clan = state.clans.get(key)?;
        Some(if clan.leader == actor {
            Role::Leader
        } else {
            clan.members.get(&actor).copied().unwrap_or(Role::Member)
        })
    }

    #[must_use]
    pub fn has_rank_permission(&self, role: Role, action: RankAction) -> bool {
        let state = self.lock();
        state
            .config
            .rank_permissions
            .get(role.as_str())
            .is_some_and(|actions| actions.iter().any(|entry| entry == action.as_str()))
    }

    fn check_rank(
        state: &ServiceState,
        clan: &Clan,
        actor: PlayerId,
        action: RankAction,
    ) -> Result<(), ClanError> {
        let role = if clan.leader == actor {
            Role::Leader
        } else {
            match clan.members.get(&actor) {
                Some(role) => *role,
                None => return Err(ClanError::TargetNotInClan),
            }
        };
        let allowed = state
            .config
            .rank_permissions
            .get(role.as_str())
            .is_some_and(|actions| actions.iter().any(|entry| entry == action.as_str()));
        if allowed {
            Ok(())
        } else {
            Err(ClanError::NotOfficer)
        }
    }

    fn award_xp(state: &mut ServiceState, key: &str, amount: u64) {
        if amount == 0 {
            return;
        }
        let step = state.config.level_xp_step.max(100);
        let Some(clan) = state.clans.get_mut(key) else {
            return;
        };
        clan.xp = clan.xp.saturating_add(amount);
        clan.level = u32::try_from(clan.xp / step)
            .unwrap_or(u32::MAX)
            .saturating_add(1);
    }

    pub fn create_clan(&self, leader: PlayerId, name: &str) -> Result<ClanView, ClanError> {
        let key = Self::normalize_name(name)?;
        let outcome = (|| {
            let mut state = self.lock();
            if state.player_clans.contains_key(&leader) {
                return Err(ClanError::AlreadyInClan);
            }
            if state.clans.contains_key(&key) {
                return Err(ClanError::NameTaken);
            }
            if state.clans.len() >= state.config.max_clans {
                return Err(ClanError::ClanLimitReached);
            }
            let mut members = BTreeMap::new();
            members.insert(leader, Role::Leader);
            let clan = Clan {
                leader,
                members,
                allies: BTreeSet::new(),
                rivals: BTreeSet::new(),
                bank: 0,
                tag: String::new(),
                home: None,
                stats: ClanStats::default(),
                friendly_fire: state.config.default_friendly_fire,
                level: 1,
                xp: 0,
            };
            state.player_clans.insert(leader, key.clone());
            state.clans.insert(key.clone(), clan);
            Self::record(&mut state, format!("clan created: {key}"));
            Ok(Self::view(&state, &key))
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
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
            tag: clan.tag.clone(),
            home: clan.home.clone(),
            stats: clan.stats.clone(),
            friendly_fire: clan.friendly_fire,
            level: clan.level,
            xp: clan.xp,
        }
    }

    pub fn disband(&self, actor: PlayerId) -> Result<String, ClanError> {
        let outcome = (|| {
            let mut state = self.lock();
            let Some(key) = state.player_clans.get(&actor).cloned() else {
                return Err(ClanError::NotInClan);
            };
            if state.clans.get(&key).ok_or(ClanError::ClanNotFound)?.leader != actor {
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
            for invites in state.invites.values_mut() {
                invites.remove(&key);
            }
            state.invites.retain(|_, invites| !invites.is_empty());
            Self::record(&mut state, format!("clan disbanded: {key}"));
            Ok(key)
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    pub fn add_member(&self, actor: PlayerId, target: PlayerId) -> Result<String, ClanError> {
        let outcome = (|| {
            let mut state = self.lock();
            let Some(key) = state.player_clans.get(&actor).cloned() else {
                return Err(ClanError::NotInClan);
            };
            if !state
                .clans
                .get(&key)
                .ok_or(ClanError::ClanNotFound)?
                .is_officer(actor)
            {
                return Err(ClanError::NotOfficer);
            }
            if state.player_clans.contains_key(&target) {
                return Err(ClanError::AlreadyInClan);
            }
            if target == actor {
                return Err(ClanError::AlreadyInClan);
            }
            let max_members = state.config.max_members;
            let clan = state.clans.get_mut(&key).ok_or(ClanError::ClanNotFound)?;
            if clan.members.len() >= max_members {
                return Err(ClanError::ClanFull);
            }
            clan.members.insert(target, Role::Member);
            state.player_clans.insert(target, key.clone());
            if let Some(invites) = state.invites.get_mut(&target) {
                invites.remove(&key);
                if invites.is_empty() {
                    state.invites.remove(&target);
                }
            }
            Self::record(&mut state, format!("member added to {key}"));
            Ok(key)
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    pub fn invite(&self, actor: PlayerId, target: PlayerId) -> Result<String, ClanError> {
        if actor == target {
            return Err(ClanError::SelfRelation);
        }
        let outcome = (|| {
            let mut state = self.lock();
            let Some(key) = state.player_clans.get(&actor).cloned() else {
                return Err(ClanError::NotInClan);
            };
            {
                let clan = state.clans.get(&key).ok_or(ClanError::ClanNotFound)?;
                Self::check_rank(&state, clan, actor, RankAction::Invite)?;
            }
            if state.player_clans.contains_key(&target) {
                return Err(ClanError::AlreadyInClan);
            }
            state.invites.entry(target).or_default().insert(key.clone());
            if let Some(clan) = state.clans.get_mut(&key) {
                clan.stats.invites_sent = clan.stats.invites_sent.saturating_add(1);
            }
            Self::record(&mut state, format!("invite sent for {key}"));
            Ok(key)
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    pub fn accept_invite(
        &self,
        player: PlayerId,
        clan_name: Option<&str>,
    ) -> Result<String, ClanError> {
        let outcome = (|| {
            let mut state = self.lock();
            if state.player_clans.contains_key(&player) {
                return Err(ClanError::AlreadyInClan);
            }
            let key = match clan_name {
                Some(raw) => {
                    let key = raw.trim().to_ascii_lowercase();
                    if !state
                        .invites
                        .get(&player)
                        .is_some_and(|invites| invites.contains(&key))
                    {
                        return Err(ClanError::InviteNotFound);
                    }
                    key
                }
                None => state
                    .invites
                    .get(&player)
                    .and_then(|invites| invites.iter().next().cloned())
                    .ok_or(ClanError::InviteNotFound)?,
            };
            let max_members = state.config.max_members;
            let clan = state.clans.get_mut(&key).ok_or(ClanError::ClanNotFound)?;
            if clan.members.len() >= max_members {
                return Err(ClanError::ClanFull);
            }
            clan.members.insert(player, Role::Member);
            {
                let Some(invites) = state.invites.get_mut(&player) else {
                    return Err(ClanError::InviteNotFound);
                };
                invites.remove(&key);
                if invites.is_empty() {
                    state.invites.remove(&player);
                }
            }
            state.player_clans.insert(player, key.clone());
            Self::record(&mut state, format!("invite accepted for {key}"));
            Ok(key)
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    pub fn decline_invite(
        &self,
        player: PlayerId,
        clan_name: Option<&str>,
    ) -> Result<String, ClanError> {
        let outcome = (|| {
            let mut state = self.lock();
            let key = match clan_name {
                Some(raw) => {
                    let key = raw.trim().to_ascii_lowercase();
                    if !state
                        .invites
                        .get(&player)
                        .is_some_and(|invites| invites.contains(&key))
                    {
                        return Err(ClanError::InviteNotFound);
                    }
                    key
                }
                None => state
                    .invites
                    .get(&player)
                    .and_then(|invites| invites.iter().next().cloned())
                    .ok_or(ClanError::InviteNotFound)?,
            };
            if let Some(invites) = state.invites.get_mut(&player) {
                invites.remove(&key);
                if invites.is_empty() {
                    state.invites.remove(&player);
                }
            }
            Self::record(&mut state, format!("invite declined for {key}"));
            Ok(key)
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    pub fn kick(&self, actor: PlayerId, target: PlayerId) -> Result<String, ClanError> {
        let outcome = (|| {
            let mut state = self.lock();
            let Some(key) = state.player_clans.get(&actor).cloned() else {
                return Err(ClanError::NotInClan);
            };
            let (leader, target_role) = {
                let clan = state.clans.get(&key).ok_or(ClanError::ClanNotFound)?;
                Self::check_rank(&state, clan, actor, RankAction::Kick)?;
                (clan.leader, clan.members.get(&target).copied())
            };
            let Some(target_role) = target_role else {
                return Err(ClanError::TargetNotInClan);
            };
            if target == actor {
                return Err(ClanError::CannotKickSelf);
            }
            if target == leader {
                return Err(ClanError::CannotKickLeader);
            }
            if actor != leader && target_role != Role::Member {
                return Err(ClanError::InsufficientRank);
            }
            let clan = state.clans.get_mut(&key).ok_or(ClanError::ClanNotFound)?;
            clan.members.remove(&target);
            clan.stats.members_kicked = clan.stats.members_kicked.saturating_add(1);
            state.player_clans.remove(&target);
            Self::record(&mut state, format!("member kicked from {key}"));
            Ok(key)
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    pub fn transfer(&self, actor: PlayerId, target: PlayerId) -> Result<String, ClanError> {
        let outcome = (|| {
            let mut state = self.lock();
            let Some(key) = state.player_clans.get(&actor).cloned() else {
                return Err(ClanError::NotInClan);
            };
            if target == actor {
                return Err(ClanError::CannotTargetLeader);
            }
            let clan = state.clans.get_mut(&key).ok_or(ClanError::ClanNotFound)?;
            if clan.leader != actor {
                return Err(ClanError::NotLeader);
            }
            if !clan.members.contains_key(&target) {
                return Err(ClanError::TargetNotInClan);
            }
            clan.leader = target;
            clan.members.insert(target, Role::Leader);
            clan.members.insert(actor, Role::Officer);
            Self::record(&mut state, format!("leadership transferred in {key}"));
            Ok(key)
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    pub fn set_tag(&self, actor: PlayerId, tag: &str) -> Result<String, ClanError> {
        let trimmed = tag.trim();
        let normalized = if trimmed.is_empty() {
            String::new()
        } else if trimmed.len() <= 6 && trimmed.chars().all(|c| c.is_ascii_alphanumeric()) {
            trimmed.to_ascii_uppercase()
        } else {
            return Err(ClanError::InvalidTag);
        };
        let outcome = (|| {
            let mut state = self.lock();
            let Some(key) = state.player_clans.get(&actor).cloned() else {
                return Err(ClanError::NotInClan);
            };
            let clan = state.clans.get_mut(&key).ok_or(ClanError::ClanNotFound)?;
            if !clan.is_officer(actor) {
                return Err(ClanError::NotOfficer);
            }
            clan.tag = normalized.clone();
            Self::record(&mut state, format!("tag updated in {key}"));
            Ok(normalized)
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    pub fn set_home(&self, actor: PlayerId, location: &Location) -> Result<(), ClanError> {
        let outcome = (|| {
            let mut state = self.lock();
            if !state.config.allow_home {
                return Err(ClanError::HomeDisabled);
            }
            let Some(key) = state.player_clans.get(&actor).cloned() else {
                return Err(ClanError::NotInClan);
            };
            let club_home = ClanHome::from_location(location);
            {
                let clan = state.clans.get(&key).ok_or(ClanError::ClanNotFound)?;
                Self::check_rank(&state, clan, actor, RankAction::SetHome)?;
            }
            let clan = state.clans.get_mut(&key).ok_or(ClanError::ClanNotFound)?;
            clan.home = Some(club_home);
            Self::record(&mut state, format!("home updated in {key}"));
            Ok(())
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    pub fn clan_home(&self, actor: PlayerId) -> Result<ClanHome, ClanError> {
        let state = self.lock();
        let key = state
            .player_clans
            .get(&actor)
            .cloned()
            .ok_or(ClanError::NotInClan)?;
        let clan = state.clans.get(&key).ok_or(ClanError::ClanNotFound)?;
        Self::check_rank(&state, clan, actor, RankAction::Home)?;
        clan.home.clone().ok_or(ClanError::HomeNotSet)
    }

    #[must_use]
    pub fn invites_for(&self, player: PlayerId) -> Vec<String> {
        self.lock()
            .invites
            .get(&player)
            .map(|invites| invites.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn set_role(&self, actor: PlayerId, target: PlayerId, role: Role) -> Result<(), ClanError> {
        if role == Role::Leader {
            return Err(ClanError::InvalidRole);
        }
        let outcome = (|| {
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
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    #[must_use]
    pub fn clan_of(&self, player: PlayerId) -> Option<String> {
        self.lock().player_clans.get(&player).cloned()
    }

    #[must_use]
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
        let outcome = (|| {
            let mut state = self.lock();
            let Some(key) = state.player_clans.get(&sender).cloned() else {
                return Err(ClanError::NotInClan);
            };
            let Some(clan) = state.clans.get(&key) else {
                return Err(ClanError::ClanNotFound);
            };
            let recipients: Vec<PlayerId> = clan.members.keys().copied().collect();
            let tag_part = if clan.tag.is_empty() {
                String::new()
            } else {
                format!("[{}]", clan.tag)
            };
            state.chat_messages = state.chat_messages.saturating_add(1);
            if let Some(clan) = state.clans.get_mut(&key) {
                clan.stats.chat_messages = clan.stats.chat_messages.saturating_add(1);
            }
            let line = format!("[Clan:{key}]{tag_part} {sender_name}: {trimmed}");
            Self::record(&mut state, format!("clan chat in {key}"));
            Ok((line, recipients))
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    pub fn set_relation(
        &self,
        actor: PlayerId,
        other_clan: &str,
        relation: Relation,
    ) -> Result<(), ClanError> {
        let other_key = other_clan.trim().to_ascii_lowercase();
        let outcome = (|| {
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
            if state.clans.get(&key).ok_or(ClanError::ClanNotFound)?.leader != actor {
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
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    pub fn deposit(&self, actor: PlayerId, amount: u64) -> Result<u64, ClanError> {
        if amount == 0 {
            return Err(ClanError::InvalidAmount);
        }
        let outcome = (|| {
            let mut state = self.lock();
            let max_bank = state.config.max_bank.min(MAX_BANK);
            let Some(key) = state.player_clans.get(&actor).cloned() else {
                return Err(ClanError::NotInClan);
            };
            let clan = state.clans.get_mut(&key).ok_or(ClanError::ClanNotFound)?;
            let next = clan
                .bank
                .checked_add(amount)
                .filter(|total| *total <= max_bank)
                .ok_or(ClanError::InvalidAmount)?;
            clan.bank = next;
            clan.stats.deposits = clan.stats.deposits.saturating_add(amount);
            state.total_deposits = state.total_deposits.saturating_add(amount);
            let deposit_xp = amount / DEPOSIT_XP_DIVISOR.max(1);
            Self::award_xp(&mut state, &key, deposit_xp);
            Self::record(&mut state, format!("bank deposit in {key}: {amount}"));
            Ok(next)
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    pub fn withdraw(&self, actor: PlayerId, amount: u64) -> Result<u64, ClanError> {
        if amount == 0 {
            return Err(ClanError::InvalidAmount);
        }
        let outcome = (|| {
            let mut state = self.lock();
            let Some(key) = state.player_clans.get(&actor).cloned() else {
                return Err(ClanError::NotInClan);
            };
            {
                let clan = state.clans.get(&key).ok_or(ClanError::ClanNotFound)?;
                Self::check_rank(&state, clan, actor, RankAction::Bank)?;
            }
            let clan = state.clans.get_mut(&key).ok_or(ClanError::ClanNotFound)?;
            if clan.bank < amount {
                return Err(ClanError::InsufficientBank);
            }
            clan.bank -= amount;
            clan.stats.withdrawals = clan.stats.withdrawals.saturating_add(amount);
            let remaining = clan.bank;
            Self::record(&mut state, format!("bank withdrawal in {key}: {amount}"));
            Ok(remaining)
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    pub fn set_friendly_fire(&self, actor: PlayerId, enabled: bool) -> Result<bool, ClanError> {
        let outcome = (|| {
            let mut state = self.lock();
            let Some(key) = state.player_clans.get(&actor).cloned() else {
                return Err(ClanError::NotInClan);
            };
            let leader = state.clans.get(&key).ok_or(ClanError::ClanNotFound)?.leader;
            if leader != actor {
                return Err(ClanError::NotLeader);
            }
            let clan = state.clans.get_mut(&key).ok_or(ClanError::ClanNotFound)?;
            clan.friendly_fire = enabled;
            Self::record(&mut state, format!("friendly fire in {key}: {enabled}"));
            Ok(enabled)
        })();
        if outcome.is_ok() {
            self.persist_state_async();
        }
        outcome
    }

    /// Returns whether `attacker` may damage `victim` under clan and alliance rules.
    #[must_use]
    pub fn can_damage(&self, attacker: PlayerId, victim: PlayerId) -> bool {
        if attacker == victim {
            return true;
        }
        let state = self.lock();
        let Some(attacker_key) = state.player_clans.get(&attacker) else {
            return true;
        };
        let Some(victim_key) = state.player_clans.get(&victim) else {
            return true;
        };
        let (Some(attacker_clan), Some(victim_clan)) =
            (state.clans.get(attacker_key), state.clans.get(victim_key))
        else {
            return true;
        };
        if attacker_key == victim_key {
            return attacker_clan.friendly_fire;
        }
        let allied =
            attacker_clan.allies.contains(victim_key) || victim_clan.allies.contains(attacker_key);
        if allied {
            attacker_clan.friendly_fire && victim_clan.friendly_fire
        } else {
            true
        }
    }

    pub fn record_damage(&self, attacker: PlayerId, victim: PlayerId) {
        if attacker == victim {
            return;
        }
        let now = self.now();
        let mut state = self.lock();
        state.last_attacker.insert(victim, (attacker, now));
    }

    fn apply_kill_locked(state: &mut ServiceState, killer: PlayerId, victim: PlayerId) {
        if killer == victim {
            return;
        }
        {
            let entry = state.player_stats.entry(killer).or_default();
            entry.kills = entry.kills.saturating_add(1);
        }
        {
            let entry = state.player_stats.entry(victim).or_default();
            entry.deaths = entry.deaths.saturating_add(1);
        }
        if let Some(killer_clan) = state.player_clans.get(&killer).cloned() {
            if let Some(clan) = state.clans.get_mut(&killer_clan) {
                clan.stats.kills = clan.stats.kills.saturating_add(1);
            }
            Self::award_xp(state, &killer_clan, KILL_XP);
        }
        if let Some(victim_clan) = state.player_clans.get(&victim).cloned() {
            if let Some(clan) = state.clans.get_mut(&victim_clan) {
                clan.stats.deaths = clan.stats.deaths.saturating_add(1);
            }
            Self::award_xp(state, &victim_clan, DEATH_XP);
        }
        Self::record(state, format!("pvp kill: {killer} eliminated {victim}"));
    }

    pub fn record_kill(&self, killer: PlayerId, victim: PlayerId) -> bool {
        if killer == victim {
            return false;
        }
        let mut state = self.lock();
        let has_attacker_clan = state.player_clans.contains_key(&killer);
        let has_victim_clan = state.player_clans.contains_key(&victim);
        if !has_attacker_clan && !has_victim_clan {
            return false;
        }
        Self::apply_kill_locked(&mut state, killer, victim);
        drop(state);
        self.persist_state_async();
        true
    }

    pub fn record_death(&self, victim: PlayerId) -> bool {
        let now = self.now();
        let killer = {
            let state = self.lock();
            state.last_attacker.get(&victim).and_then(|(attacker, at)| {
                (now.saturating_sub(*at) <= ASSIST_WINDOW_MS).then_some(*attacker)
            })
        };
        let Some(killer) = killer else {
            return false;
        };
        {
            let mut state = self.lock();
            state.last_attacker.remove(&victim);
            let has_attacker_clan = state.player_clans.contains_key(&killer);
            let has_victim_clan = state.player_clans.contains_key(&victim);
            if !has_attacker_clan && !has_victim_clan {
                return false;
            }
            Self::apply_kill_locked(&mut state, killer, victim);
        }
        self.persist_state_async();
        true
    }

    #[must_use]
    pub fn player_stats(&self, player: PlayerId) -> PlayerStats {
        self.lock()
            .player_stats
            .get(&player)
            .cloned()
            .unwrap_or_default()
    }

    #[must_use]
    pub fn player_clan_summary(&self, player: PlayerId) -> Option<ClanSummary> {
        let state = self.lock();
        let key = state.player_clans.get(&player)?;
        let clan = state.clans.get(key)?;
        Some(ClanSummary {
            name: key.clone(),
            tag: clan.tag.clone(),
            level: clan.level,
            xp: clan.xp,
            bank: clan.bank,
            members: clan.members.len(),
            kills: clan.stats.kills,
            deaths: clan.stats.deaths,
            kdr: clan.stats.kdr(),
        })
    }

    #[must_use]
    pub fn leaderboard(&self, limit: usize) -> Vec<ClanLeaderboardEntry> {
        let state = self.lock();
        let mut entries: Vec<ClanLeaderboardEntry> = state
            .clans
            .iter()
            .map(|(name, clan)| ClanLeaderboardEntry {
                name: name.clone(),
                tag: clan.tag.clone(),
                level: clan.level,
                xp: clan.xp,
                bank: clan.bank,
                kills: clan.stats.kills,
                deaths: clan.stats.deaths,
                kdr: clan.stats.kdr(),
            })
            .collect();
        entries.sort_by(|a, b| {
            b.level
                .cmp(&a.level)
                .then_with(|| b.xp.cmp(&a.xp))
                .then_with(|| b.kills.cmp(&a.kills))
                .then_with(|| b.bank.cmp(&a.bank))
                .then_with(|| a.name.cmp(&b.name))
        });
        entries.truncate(limit.max(1));
        entries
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
    let command_service = Arc::clone(&service);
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
            )
            .subcommand(
                CommandSpec::new("invite")
                    .arg(ArgSpec::required("player").with_type(ArgumentType::Word)),
            )
            .subcommand(
                CommandSpec::new("accept")
                    .arg(ArgSpec::optional("clan").with_type(ArgumentType::Word)),
            )
            .subcommand(
                CommandSpec::new("decline")
                    .arg(ArgSpec::optional("clan").with_type(ArgumentType::Word)),
            )
            .subcommand(
                CommandSpec::new("kick")
                    .arg(ArgSpec::required("player").with_type(ArgumentType::Word)),
            )
            .subcommand(
                CommandSpec::new("promote")
                    .arg(ArgSpec::required("player").with_type(ArgumentType::Word)),
            )
            .subcommand(
                CommandSpec::new("demote")
                    .arg(ArgSpec::required("player").with_type(ArgumentType::Word)),
            )
            .subcommand(
                CommandSpec::new("transfer")
                    .arg(ArgSpec::required("player").with_type(ArgumentType::Word)),
            )
            .subcommand(
                CommandSpec::new("tag").arg(ArgSpec::optional("tag").with_type(ArgumentType::Word)),
            )
            .subcommand(CommandSpec::new("sethome"))
            .subcommand(CommandSpec::new("home"))
            .subcommand(CommandSpec::new("stats"))
            .subcommand(
                CommandSpec::new("friendlyfire")
                    .arg(ArgSpec::required("state").with_type(ArgumentType::Word)),
            )
            .subcommand(CommandSpec::new("top").arg(
                ArgSpec::optional("count").with_type(ArgumentType::Integer { min: 1, max: 50 }),
            ))
            .subcommand(CommandSpec::new("leaderboard"))
            .subcommand(CommandSpec::new("kdr"))
            .subcommand(CommandSpec::new("reload")),
        Box::new(move |command_ctx, server, sink| {
            handle_clan_command(&command_service, command_ctx, server, sink)
        }),
    )?;
    let chat_service = Arc::clone(&service);
    ctx.register_command(
        CommandSpec::new("c")
            .description("Send a message to your clan chat")
            .usage("/c <message:greedy>")
            .arg(ArgSpec::required("message").with_type(ArgumentType::GreedyString)),
        Box::new(move |command_ctx, server, sink| {
            let Some(player) = command_ctx.actor.player_id() else {
                let message = format!("{CLAN_PREFIX} Player-only command.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let text = command_ctx.args.join(" ");
            match chat_service.send_clan_chat(player, command_ctx.actor.name(), &text) {
                Ok((line, recipients)) => {
                    for member in recipients {
                        let _ = server.with_player(member, &mut |target| {
                            target.send_component(&Component::text(line.clone()));
                        });
                    }
                    CommandResult::Ok(None)
                }
                Err(err) => {
                    let message = format!("{CLAN_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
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
        let usage = "[Clans] Usage: /clan <create|disband|add|invite|accept|decline|kick|role|promote|demote|transfer|tag|sethome|home|stats|friendlyfire|top|leaderboard|kdr|chat|ally|rival|neutral|bank|deposit|withdraw|reload>";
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
        "invite" => {
            let Some(raw) = ctx.args.get(1) else {
                return CommandResult::Usage("/clan invite <player:word>".to_owned());
            };
            let Some(target) = resolve_player(server, raw) else {
                return reply(sink, Err(ClanError::TargetNotInClan));
            };
            reply(
                sink,
                service
                    .invite(player, target)
                    .map(|name| format!("Invited player to clan '{name}'.")),
            )
        }
        "accept" => reply(
            sink,
            service
                .accept_invite(player, ctx.args.get(1).map(String::as_str))
                .map(|name| format!("You joined clan '{name}'.")),
        ),
        "decline" => reply(
            sink,
            service
                .decline_invite(player, ctx.args.get(1).map(String::as_str))
                .map(|name| format!("Declined invite to clan '{name}'.")),
        ),
        "kick" => {
            let Some(raw) = ctx.args.get(1) else {
                return CommandResult::Usage("/clan kick <player:word>".to_owned());
            };
            let Some(target) = resolve_player(server, raw) else {
                return reply(sink, Err(ClanError::TargetNotInClan));
            };
            reply(
                sink,
                service
                    .kick(player, target)
                    .map(|name| format!("Kicked player from clan '{name}'.")),
            )
        }
        "promote" | "demote" => {
            let Some(raw) = ctx.args.get(1) else {
                return CommandResult::Usage(format!("/clan {sub} <player:word>"));
            };
            let Some(target) = resolve_player(server, raw) else {
                return reply(sink, Err(ClanError::TargetNotInClan));
            };
            let role = if sub == "promote" {
                Role::Officer
            } else {
                Role::Member
            };
            reply(
                sink,
                service
                    .set_role(player, target, role)
                    .map(|()| format!("Role set to {}.", role.as_str())),
            )
        }
        "transfer" => {
            let Some(raw) = ctx.args.get(1) else {
                return CommandResult::Usage("/clan transfer <player:word>".to_owned());
            };
            let Some(target) = resolve_player(server, raw) else {
                return reply(sink, Err(ClanError::TargetNotInClan));
            };
            reply(
                sink,
                service
                    .transfer(player, target)
                    .map(|name| format!("Transferred leadership of clan '{name}'.")),
            )
        }
        "tag" => {
            let tag = ctx
                .args
                .iter()
                .skip(1)
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            reply(
                sink,
                service.set_tag(player, &tag).map(|tag| {
                    if tag.is_empty() {
                        "Cleared clan tag.".to_owned()
                    } else {
                        format!("Clan tag set to [{tag}].")
                    }
                }),
            )
        }
        "sethome" => {
            let mut location = None;
            server.with_player(player, &mut |self_player| {
                location = Some(self_player.location());
            });
            let Some(location) = location else {
                return reply(sink, Err(ClanError::PlayerOffline));
            };
            reply(
                sink,
                service
                    .set_home(player, &location)
                    .map(|()| "Clan home set.".to_owned()),
            )
        }
        "home" => match service.clan_home(player) {
            Ok(home) => {
                let location = match home.to_location() {
                    Ok(location) => location,
                    Err(err) => return reply(sink, Err(err)),
                };
                let mut ok = false;
                server.with_player(player, &mut |self_player| {
                    ok = self_player.teleport(location.clone()).is_ok();
                });
                if ok {
                    reply(sink, Ok("Teleported to clan home.".to_owned()))
                } else {
                    reply(sink, Err(ClanError::PlayerOffline))
                }
            }
            Err(err) => reply(sink, Err(err)),
        },
        "stats" => match service.clan_of(player) {
            Some(name) => match service.clan_info(&name) {
                Some(view) => {
                    let message = format!(
                        "Clan '{}' [{}] members={} bank={} allies={} rivals={} deposits={} withdrawals={} messages={} invites={} kicks={}",
                        view.name,
                        if view.tag.is_empty() { "-" } else { &view.tag },
                        view.members.len(),
                        view.bank,
                        view.allies.len(),
                        view.rivals.len(),
                        view.stats.deposits,
                        view.stats.withdrawals,
                        view.stats.chat_messages,
                        view.stats.invites_sent,
                        view.stats.members_kicked
                    );
                    reply(sink, Ok(message))
                }
                None => reply(sink, Err(ClanError::ClanNotFound)),
            },
            None => reply(sink, Err(ClanError::NotInClan)),
        },
        "friendlyfire" => {
            let Some(state_token) = ctx.args.get(1) else {
                return CommandResult::Usage("/clan friendlyfire <on|off>".to_owned());
            };
            let enabled = match state_token.to_ascii_lowercase().as_str() {
                "on" | "true" | "enable" | "enabled" => true,
                "off" | "false" | "disable" | "disabled" => false,
                _ => return CommandResult::Usage("/clan friendlyfire <on|off>".to_owned()),
            };
            reply(
                sink,
                service.set_friendly_fire(player, enabled).map(|state| {
                    format!("Friendly fire is now {}.", if state { "on" } else { "off" })
                }),
            )
        }
        "top" | "leaderboard" => {
            let limit = ctx
                .args
                .get(1)
                .and_then(|raw| raw.parse::<usize>().ok())
                .unwrap_or(5)
                .clamp(1, 50);
            let entries = service.leaderboard(limit);
            if entries.is_empty() {
                return reply(sink, Ok("Leaderboard is empty.".to_owned()));
            }
            let rendered: Vec<String> = entries
                .iter()
                .enumerate()
                .map(|(index, entry)| {
                    format!(
                        "#{} {} [{}] lvl={} xp={} kdr={:.2} bank={}",
                        index + 1,
                        entry.name,
                        if entry.tag.is_empty() {
                            "-"
                        } else {
                            &entry.tag
                        },
                        entry.level,
                        entry.xp,
                        entry.kdr,
                        entry.bank
                    )
                })
                .collect();
            reply(sink, Ok(format!("Leaderboard: {}", rendered.join(" | "))))
        }
        "kdr" => {
            let stats = service.player_stats(player);
            reply(
                sink,
                Ok(format!(
                    "Your KDR: {:.2} (kills={}, deaths={})",
                    stats.kdr(),
                    stats.kills,
                    stats.deaths
                )),
            )
        }
        "reload" => {
            let store =
                sunrise_plugin_sdk::config::ScopedConfigStore::new(server.config(), PLUGIN_NAME);
            match service.reload_config(&store) {
                Ok(config) => {
                    let message = format!(
                        "Reloaded config: max_clans={} max_members={} max_bank={} allow_home={}",
                        config.max_clans, config.max_members, config.max_bank, config.allow_home
                    );
                    reply(sink, Ok(message))
                }
                Err(err) => {
                    let full = format!("{CLAN_PREFIX} Reload failed: {err}");
                    sink.send_message(&full);
                    CommandResult::Error(full)
                }
            }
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

fn register_events(ctx: &mut PluginContext<'_>, service: Arc<ClanService>) {
    let damage_service = Arc::clone(&service);
    ctx.subscribe_cancellable::<EntityDamageByEntityEvent>(
        EventPriority::High,
        false,
        move |event, server| {
            if event.cancelled {
                return;
            }
            let (Some(attacker), Some(victim)) = (
                server.player_by_entity(event.damager_id),
                server.player_by_entity(event.entity_id),
            ) else {
                return;
            };
            if attacker == victim {
                return;
            }
            if !damage_service.can_damage(attacker, victim) {
                event.set_cancelled(true);
                return;
            }
            damage_service.record_damage(attacker, victim);
        },
    );
    let death_service = Arc::clone(&service);
    ctx.subscribe::<PlayerDeathEvent>(EventPriority::Monitor, move |event, _server| {
        if event.cancelled {
            return;
        }
        death_service.record_death(event.player);
    });
}

impl Plugin for SunriseClansPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let config_result = {
            let store = ctx.config();
            let loaded = load_config(&store);
            if !store.exists(CONFIG_PATH) {
                let config = ClansConfig::default().normalized();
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
        register_commands(ctx, Arc::clone(&self.service))?;
        register_events(ctx, Arc::clone(&self.service));
        let _ = placeholders::install_papi_expansion(ctx.server(), Arc::clone(&self.service));
        ctx.register_service(Arc::clone(&self.service))?;
        ctx.logger().info(PLUGIN_NAME, "enabled");
        Ok(())
    }

    fn on_disable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let _ = placeholders::unregister_papi_expansion(ctx.server());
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

    #[test]
    fn invites_kick_promote_transfer_tag_home_and_stats() {
        let service = ClanService::new();
        let leader = PlayerId::new(1);
        let member = PlayerId::new(2);
        let recruit = PlayerId::new(3);
        ok(service.create_clan(leader, "alpha"));
        ok(service.invite(leader, member));
        assert_eq!(service.invites_for(member), vec!["alpha".to_owned()]);
        ok(service.accept_invite(member, Some("alpha")));
        assert_eq!(service.clan_of(member).as_deref(), Some("alpha"));
        ok(service.invite(leader, recruit));
        ok(service.accept_invite(recruit, None));
        ok(service.set_role(leader, member, Role::Officer));
        ok(service.kick(member, recruit));
        assert_eq!(service.clan_of(recruit), None);
        assert_eq!(service.set_tag(member, "alp1"), Ok("ALP1".to_owned()));
        let world = ok(WorldId::new("overworld"));
        let home = Location::new(world, 1.0, 64.0, 2.0, 0.0, 0.0);
        ok(service.set_home(leader, &home));
        assert_eq!(
            ok(service.clan_home(member)),
            ClanHome::from_location(&home)
        );
        ok(service.transfer(leader, member));
        let info = ok(service.clan_info("alpha").ok_or("missing"));
        assert_eq!(info.leader, member);
        assert_eq!(info.members.get(&leader), Some(&Role::Officer));
        assert_eq!(info.members.get(&member), Some(&Role::Leader));
        assert_eq!(info.tag, "ALP1");
        let (line, _) = ok(service.send_clan_chat(member, "Bob", "hello"));
        assert!(line.starts_with("[Clan:alpha][ALP1] Bob:"));
        ok(service.deposit(leader, 50));
        let info = ok(service.clan_info("alpha").ok_or("missing"));
        assert_eq!(info.stats.invites_sent, 2);
        assert_eq!(info.stats.members_kicked, 1);
        assert_eq!(info.stats.deposits, 50);
        assert_eq!(info.stats.chat_messages, 1);
    }

    #[test]
    fn crash_restart_restores_clans_bank_invites_and_home() {
        let dir =
            std::env::temp_dir().join(format!("sunrise-clans-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ok(std::fs::create_dir_all(&dir));
        let service = ClanService::new();
        service.set_data_dir(dir.clone());
        let leader = PlayerId::new(1);
        let member = PlayerId::new(2);
        let pending = PlayerId::new(3);
        ok(service.create_clan(leader, "restart_clan"));
        ok(service.invite(leader, member));
        ok(service.accept_invite(member, None));
        ok(service.invite(leader, pending));
        ok(service.set_tag(leader, "RST"));
        let world = ok(WorldId::new("overworld"));
        ok(service.set_home(leader, &Location::new(world, 4.0, 70.0, -3.0, 0.0, 0.0)));
        ok(service.deposit(leader, 125));
        ok(service.persist_state());

        let restarted = ClanService::new();
        restarted.set_data_dir(dir.clone());
        assert!(ok(restarted.load_state()));
        let info = ok(restarted.clan_info("restart_clan").ok_or("missing"));
        assert_eq!(info.leader, leader);
        assert_eq!(info.members.get(&member), Some(&Role::Member));
        assert_eq!(info.bank, 125);
        assert_eq!(info.tag, "RST");
        assert!(info.home.is_some());
        assert_eq!(
            restarted.invites_for(pending),
            vec!["restart_clan".to_owned()]
        );
        assert_eq!(restarted.clan_of(member).as_deref(), Some("restart_clan"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rank_permissions_gate_home_bank_invite_and_kick() {
        let service = ClanService::new();
        let leader = PlayerId::new(1);
        let member = PlayerId::new(2);
        let outsider = PlayerId::new(3);
        ok(service.create_clan(leader, "ranks"));
        ok(service.invite(leader, member));
        ok(service.accept_invite(member, None));
        assert_eq!(service.invite(member, outsider), Err(ClanError::NotOfficer));
        assert_eq!(
            service.set_home(
                member,
                &Location::new(ok(WorldId::new("overworld")), 0.0, 64.0, 0.0, 0.0, 0.0)
            ),
            Err(ClanError::NotOfficer)
        );
        ok(service.deposit(member, 50));
        assert_eq!(service.withdraw(member, 10), Err(ClanError::NotOfficer));
        ok(service.set_role(leader, member, Role::Officer));
        assert_eq!(ok(service.withdraw(member, 10)), 40);
        ok(service.invite(member, outsider));
        ok(service.accept_invite(outsider, None));
        assert_eq!(
            service.kick(member, leader),
            Err(ClanError::CannotKickLeader)
        );
        assert_eq!(service.kick(member, outsider), Ok("ranks".to_owned()));
        ok(service.set_role(leader, member, Role::Member));

        let mut perms = default_rank_permissions();
        perms.insert(
            "member".to_owned(),
            vec!["home".to_owned(), "invite".to_owned()],
        );
        service.replace_config(ClansConfig {
            rank_permissions: perms,
            ..ClansConfig::default()
        });
        ok(service.invite(member, outsider));
        assert_eq!(service.withdraw(member, 5), Err(ClanError::NotOfficer));
    }

    #[test]
    fn friendly_fire_toggle_protects_clan_and_allies() {
        let service = ClanService::new();
        let a = PlayerId::new(1);
        let a_member = PlayerId::new(2);
        let b = PlayerId::new(3);
        let b_member = PlayerId::new(4);
        let stranger = PlayerId::new(5);
        ok(service.create_clan(a, "alpha"));
        ok(service.add_member(a, a_member));
        ok(service.create_clan(b, "beta"));
        ok(service.add_member(b, b_member));
        assert!(!service.can_damage(a, a_member));
        assert_eq!(
            service.set_friendly_fire(a_member, true),
            Err(ClanError::NotLeader)
        );
        ok(service.set_friendly_fire(a, true));
        assert!(service.can_damage(a, a_member));
        ok(service.set_relation(a, "beta", Relation::Ally));
        assert!(!service.can_damage(a, b));
        ok(service.set_friendly_fire(b, true));
        assert!(service.can_damage(a, b));
        assert!(service.can_damage(a, stranger));
        assert!(service.can_damage(a, b_member));
    }

    #[test]
    fn pvp_kills_levelling_leaderboard_and_persistence() {
        let now = Arc::new(std::sync::atomic::AtomicU64::new(1_000));
        let clock_now = Arc::clone(&now);
        let service = ClanService::with_clock(Arc::new(move || {
            clock_now.load(std::sync::atomic::Ordering::SeqCst)
        }));
        let a = PlayerId::new(1);
        let b = PlayerId::new(2);
        ok(service.create_clan(a, "alpha"));
        ok(service.create_clan(b, "beta"));
        ok(service.set_tag(a, "AAA"));
        service.record_damage(a, b);
        now.store(2_000, std::sync::atomic::Ordering::SeqCst);
        assert!(service.record_death(b));
        assert_eq!(service.player_stats(a).kills, 1);
        assert_eq!(service.player_stats(b).deaths, 1);
        assert_eq!(
            ok(service.clan_info("alpha").ok_or("missing")).stats.kills,
            1
        );
        assert_eq!(
            ok(service.clan_info("beta").ok_or("missing")).stats.deaths,
            1
        );
        let info = ok(service.clan_info("alpha").ok_or("missing"));
        assert_eq!(info.xp, KILL_XP);
        assert_eq!(info.level, 1);
        ok(service.deposit(a, 10_000));
        let info = ok(service.clan_info("alpha").ok_or("missing"));
        assert_eq!(info.level, 2);
        let board = service.leaderboard(10);
        assert_eq!(board[0].name, "alpha");
        assert_eq!(board[0].tag, "AAA");
        assert_eq!(board[0].kills, 1);
        assert!(board[0].kdr > 0.0);

        let dir = std::env::temp_dir().join(format!("sunrise-clans-stats-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ok(std::fs::create_dir_all(&dir));
        service.set_data_dir(dir.clone());
        ok(service.persist_state());
        let restarted = ClanService::new();
        restarted.set_data_dir(dir.clone());
        assert!(ok(restarted.load_state()));
        let info = ok(restarted.clan_info("alpha").ok_or("missing"));
        assert_eq!(info.stats.kills, 1);
        assert_eq!(info.xp, KILL_XP + 1_000);
        assert_eq!(restarted.player_stats(a).kills, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
