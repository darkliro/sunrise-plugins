#![forbid(unsafe_code)]
//! `sunrise-quests`: daily and weekly quests with per-player progress and rewards.

use std::collections::{BTreeMap, BTreeSet};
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
use sunrise_plugin_sdk::event::EventPriority;
use sunrise_plugin_sdk::events::block::BlockBreakEvent;
use sunrise_plugin_sdk::events::entity::EntityDamageByEntityEvent;
use sunrise_plugin_sdk::events::inventory::CraftItemEvent;
use sunrise_plugin_sdk::events::player::PlayerChangedWorldEvent;
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext, ServerContext};
use sunrise_plugin_sdk::world_services::EconomyProvider;

pub const PLUGIN_NAME: &str = "sunrise-quests";
pub const ADMIN_PERMISSION: &str = "sunrise.quests.admin";
pub const CONFIG_PATH: &str = "quests.toml";
pub const STATE_FILE: &str = "quests-state.json";
const STATE_VERSION: u32 = 1;
pub const QUESTS_PREFIX: &str = "[Quests]";
pub const DAY_MS: u64 = 86_400_000;
pub const WEEK_MS: u64 = 7 * DAY_MS;
pub const MAX_QUESTS: usize = 128;
pub const MAX_PARTY_SIZE: usize = 8;

mod placeholders;

mod storage;
use crate::storage::{atomic_write, confined_read_path, confined_write_path};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct QuestsConfig {
    pub quests: Vec<QuestDefinition>,
    pub payout_enabled: bool,
    pub prerequisites: BTreeMap<String, Vec<String>>,
    pub cooldowns_ms: BTreeMap<String, u64>,
    pub chains: Vec<QuestChainDefinition>,
    pub daily_rotation: Vec<String>,
    pub weekly_rotation: Vec<String>,
    pub daily_rotation_count: u32,
    pub weekly_rotation_count: u32,
}

impl Default for QuestsConfig {
    fn default() -> Self {
        Self {
            quests: Vec::new(),
            payout_enabled: true,
            prerequisites: BTreeMap::new(),
            cooldowns_ms: BTreeMap::new(),
            chains: Vec::new(),
            daily_rotation: Vec::new(),
            weekly_rotation: Vec::new(),
            daily_rotation_count: 0,
            weekly_rotation_count: 0,
        }
    }
}

impl QuestsConfig {
    #[must_use]
    pub fn normalized(mut self) -> Self {
        self.daily_rotation_count = self.daily_rotation_count.min(32);
        self.weekly_rotation_count = self.weekly_rotation_count.min(32);
        self
    }
}

pub fn load_config(store: &dyn ConfigStore) -> SdkResult<QuestsConfig> {
    match store.load_raw(CONFIG_PATH)? {
        Some(raw) => toml::from_str::<QuestsConfig>(&raw)
            .map(QuestsConfig::normalized)
            .map_err(|err| {
                sunrise_plugin_sdk::error::SdkError::ConfigError(format!(
                    "invalid {CONFIG_PATH}: {err}"
                ))
            }),
        None => Ok(QuestsConfig::default().normalized()),
    }
}

pub fn save_config(store: &dyn ConfigStore, config: &QuestsConfig) -> SdkResult<()> {
    let normalized = config.clone().normalized();
    let raw = toml::to_string(&normalized).map_err(|err| {
        sunrise_plugin_sdk::error::SdkError::ConfigError(format!(
            "failed to render {CONFIG_PATH}: {err}"
        ))
    })?;
    store.save_raw(CONFIG_PATH, &raw)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestPeriod {
    Daily,
    Weekly,
}

impl QuestPeriod {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Daily => "daily",
            Self::Weekly => "weekly",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "daily" => Some(Self::Daily),
            "weekly" => Some(Self::Weekly),
            _ => None,
        }
    }

    #[must_use]
    pub const fn index(self, now_ms: u64) -> u64 {
        match self {
            Self::Daily => now_ms / DAY_MS,
            Self::Weekly => now_ms / WEEK_MS,
        }
    }
}

impl fmt::Display for QuestPeriod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestKind {
    Break,
    Kill,
    Craft,
    Visit,
}

impl QuestKind {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Break => "break",
            Self::Kill => "kill",
            Self::Craft => "craft",
            Self::Visit => "visit",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "break" => Some(Self::Break),
            "kill" => Some(Self::Kill),
            "craft" => Some(Self::Craft),
            "visit" => Some(Self::Visit),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestDefinition {
    pub id: String,
    pub name: String,
    pub kind: QuestKind,
    pub target: String,
    pub amount: u32,
    pub period: QuestPeriod,
    pub reward_coins: u64,
    pub reward_xp: u64,
}

impl QuestDefinition {
    #[must_use]
    pub fn matches(&self, kind: QuestKind, target: &str) -> bool {
        self.kind == kind && (self.target == "*" || self.target.eq_ignore_ascii_case(target))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuestChainDefinition {
    pub id: String,
    pub name: String,
    pub steps: Vec<String>,
    pub reward_coins: u64,
    pub reward_xp: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ChainProgressView {
    pub id: String,
    pub name: String,
    pub steps: Vec<String>,
    pub current_step: usize,
    pub completed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PlayerQuestView {
    pub id: String,
    pub name: String,
    pub kind: QuestKind,
    pub target: String,
    pub period: QuestPeriod,
    pub progress: u32,
    pub amount: u32,
    pub completed: bool,
    pub claimed: bool,
    pub reward_coins: u64,
    pub reward_xp: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ClaimReward {
    pub quest_id: String,
    pub coins: u64,
    pub xp: u64,
    pub chain_id: Option<String>,
    pub chain_coins: u64,
    pub chain_xp: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuestError {
    InvalidDefinition,
    DuplicateQuest,
    TooManyQuests,
    UnknownQuest,
    NotCompleted,
    AlreadyClaimed,
    PrerequisiteMissing,
    OnCooldown(u64),
    QuestNotActive,
    AlreadyInParty,
    NotInParty,
    PartyFull,
}

impl fmt::Display for QuestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDefinition => {
                f.write_str("quest id, target and amount must be valid and rewards non-zero")
            }
            Self::DuplicateQuest => f.write_str("a quest with that id already exists"),
            Self::TooManyQuests => f.write_str("too many quests configured"),
            Self::UnknownQuest => f.write_str("quest was not found"),
            Self::NotCompleted => f.write_str("quest is not completed yet"),
            Self::AlreadyClaimed => f.write_str("quest reward was already claimed"),
            Self::PrerequisiteMissing => f.write_str("quest prerequisites are not completed"),
            Self::OnCooldown(remaining) => {
                write!(f, "quest is on cooldown for {} ms", remaining)
            }
            Self::QuestNotActive => f.write_str("quest is not in the current rotation"),
            Self::AlreadyInParty => f.write_str("player is already in a party"),
            Self::NotInParty => f.write_str("player is not in a party"),
            Self::PartyFull => f.write_str("party is full"),
        }
    }
}

impl std::error::Error for QuestError {}

fn validate_definition(definition: &QuestDefinition) -> Result<(), QuestError> {
    let valid_id = !definition.id.is_empty()
        && definition.id.len() <= 32
        && definition
            .id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !valid_id
        || definition.name.trim().is_empty()
        || definition.target.trim().is_empty()
        || definition.amount == 0
        || (definition.reward_coins == 0 && definition.reward_xp == 0)
    {
        return Err(QuestError::InvalidDefinition);
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ProgressEntry {
    progress: u32,
    completed: bool,
    claimed: bool,
    period_index: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    quests: Vec<QuestDefinition>,
    #[serde(default)]
    progress: BTreeMap<PlayerId, BTreeMap<String, ProgressEntry>>,
    #[serde(default)]
    events_recorded: u64,
    #[serde(default)]
    completions: u64,
    #[serde(default)]
    claims: u64,
    #[serde(default)]
    coins_awarded: u64,
    #[serde(default)]
    xp_awarded: u64,
    #[serde(default)]
    completed_quests: BTreeMap<PlayerId, BTreeSet<String>>,
    #[serde(default)]
    completed_chains: BTreeMap<PlayerId, BTreeSet<String>>,
    #[serde(default)]
    last_claim: BTreeMap<PlayerId, BTreeMap<String, u64>>,
    #[serde(default)]
    parties: BTreeMap<PlayerId, BTreeSet<PlayerId>>,
    #[serde(default)]
    chain_completions: u64,
    #[serde(default)]
    party_progress_shared: u64,
    #[serde(default)]
    prerequisites: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    cooldowns_ms: BTreeMap<String, u64>,
    #[serde(default)]
    chains: Vec<QuestChainDefinition>,
    #[serde(default)]
    daily_rotation: Vec<String>,
    #[serde(default)]
    weekly_rotation: Vec<String>,
    #[serde(default)]
    daily_rotation_count: u32,
    #[serde(default)]
    weekly_rotation_count: u32,
}

struct QuestsState {
    quests: BTreeMap<String, QuestDefinition>,
    progress: BTreeMap<PlayerId, BTreeMap<String, ProgressEntry>>,
    events_recorded: u64,
    completions: u64,
    claims: u64,
    coins_awarded: u64,
    xp_awarded: u64,
    payout_enabled: bool,
    prerequisites: BTreeMap<String, Vec<String>>,
    cooldowns_ms: BTreeMap<String, u64>,
    chains: Vec<QuestChainDefinition>,
    daily_rotation: Vec<String>,
    weekly_rotation: Vec<String>,
    daily_rotation_count: u32,
    weekly_rotation_count: u32,
    completed_quests: BTreeMap<PlayerId, BTreeSet<String>>,
    completed_chains: BTreeMap<PlayerId, BTreeSet<String>>,
    last_claim: BTreeMap<PlayerId, BTreeMap<String, u64>>,
    parties: BTreeMap<PlayerId, BTreeSet<PlayerId>>,
    chain_completions: u64,
    party_progress_shared: u64,
    revision: u64,
}

pub struct QuestsService {
    state: Mutex<QuestsState>,
    data_dir: Mutex<Option<PathBuf>>,
    write_lock: Arc<Mutex<()>>,
    last_written_revision: Arc<Mutex<u64>>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl QuestsService {
    #[must_use]
    pub fn new() -> Self {
        Self::with_clock(Arc::new(system_clock_millis))
    }

    #[must_use]
    pub fn with_clock(clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        Self {
            state: Mutex::new(QuestsState {
                quests: BTreeMap::new(),
                progress: BTreeMap::new(),
                events_recorded: 0,
                completions: 0,
                claims: 0,
                coins_awarded: 0,
                xp_awarded: 0,
                payout_enabled: true,
                prerequisites: BTreeMap::new(),
                cooldowns_ms: BTreeMap::new(),
                chains: Vec::new(),
                daily_rotation: Vec::new(),
                weekly_rotation: Vec::new(),
                daily_rotation_count: 0,
                weekly_rotation_count: 0,
                completed_quests: BTreeMap::new(),
                completed_chains: BTreeMap::new(),
                last_claim: BTreeMap::new(),
                parties: BTreeMap::new(),
                chain_completions: 0,
                party_progress_shared: 0,
                revision: 0,
            }),
            data_dir: Mutex::new(None),
            write_lock: Arc::new(Mutex::new(())),
            last_written_revision: Arc::new(Mutex::new(0)),
            clock,
        }
    }

    pub fn set_data_dir(&self, dir: PathBuf) {
        *self.data_dir.lock().unwrap_or_else(PoisonError::into_inner) = Some(dir);
    }

    fn lock(&self) -> MutexGuard<'_, QuestsState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn now(&self) -> u64 {
        (self.clock)()
    }

    #[must_use]
    pub fn config(&self) -> QuestsConfig {
        let state = self.lock();
        QuestsConfig {
            quests: state.quests.values().cloned().collect(),
            payout_enabled: state.payout_enabled,
            prerequisites: state.prerequisites.clone(),
            cooldowns_ms: state.cooldowns_ms.clone(),
            chains: state.chains.clone(),
            daily_rotation: state.daily_rotation.clone(),
            weekly_rotation: state.weekly_rotation.clone(),
            daily_rotation_count: state.daily_rotation_count,
            weekly_rotation_count: state.weekly_rotation_count,
        }
    }

    pub fn apply_config(&self, config: QuestsConfig) -> Result<(), QuestError> {
        let config = config.normalized();
        for definition in &config.quests {
            validate_definition(definition)?;
        }
        if config.quests.len() > MAX_QUESTS {
            return Err(QuestError::TooManyQuests);
        }
        for chain in &config.chains {
            if chain.id.trim().is_empty() || chain.steps.is_empty() {
                return Err(QuestError::InvalidDefinition);
            }
        }
        let mut state = self.lock();
        state.payout_enabled = config.payout_enabled;
        state.prerequisites = config.prerequisites;
        state.cooldowns_ms = config.cooldowns_ms;
        state.chains = config.chains;
        state.daily_rotation = config.daily_rotation;
        state.weekly_rotation = config.weekly_rotation;
        state.daily_rotation_count = config.daily_rotation_count;
        state.weekly_rotation_count = config.weekly_rotation_count;
        for definition in config.quests {
            state.quests.insert(definition.id.clone(), definition);
        }
        state.revision = state.revision.saturating_add(1);
        Ok(())
    }

    pub fn reload_config(&self, store: &dyn ConfigStore) -> SdkResult<QuestsConfig> {
        let config = load_config(store)?;
        self.apply_config(config.clone())
            .map_err(|err| sunrise_plugin_sdk::error::SdkError::ConfigError(err.to_string()))?;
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
        Some((
            dir,
            state.revision,
            StoredState {
                version: STATE_VERSION,
                quests: state.quests.values().cloned().collect(),
                progress: state.progress.clone(),
                events_recorded: state.events_recorded,
                completions: state.completions,
                claims: state.claims,
                coins_awarded: state.coins_awarded,
                xp_awarded: state.xp_awarded,
                completed_quests: state.completed_quests.clone(),
                completed_chains: state.completed_chains.clone(),
                last_claim: state.last_claim.clone(),
                parties: state.parties.clone(),
                chain_completions: state.chain_completions,
                party_progress_shared: state.party_progress_shared,
                prerequisites: state.prerequisites.clone(),
                cooldowns_ms: state.cooldowns_ms.clone(),
                chains: state.chains.clone(),
                daily_rotation: state.daily_rotation.clone(),
                weekly_rotation: state.weekly_rotation.clone(),
                daily_rotation_count: state.daily_rotation_count,
                weekly_rotation_count: state.weekly_rotation_count,
            },
        ))
    }

    /// Restores quest definitions, player progress and counters after a restart.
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
        let mut quests = BTreeMap::new();
        for definition in stored.quests {
            if validate_definition(&definition).is_ok() {
                quests.insert(definition.id.clone(), definition);
            }
        }
        let mut progress = BTreeMap::new();
        for (player, entries) in stored.progress {
            let filtered: BTreeMap<String, ProgressEntry> = entries
                .into_iter()
                .filter(|(id, _)| quests.contains_key(id))
                .collect();
            if !filtered.is_empty() {
                progress.insert(player, filtered);
            }
        }
        let mut state = self.lock();
        state.quests = quests;
        state.progress = progress;
        state.events_recorded = stored.events_recorded;
        state.completions = stored.completions;
        state.claims = stored.claims;
        state.coins_awarded = stored.coins_awarded;
        state.xp_awarded = stored.xp_awarded;
        state.completed_quests = stored.completed_quests;
        state.completed_chains = stored.completed_chains;
        state.last_claim = stored.last_claim;
        state.parties = stored.parties;
        state.chain_completions = stored.chain_completions;
        state.party_progress_shared = stored.party_progress_shared;
        state.prerequisites = stored.prerequisites;
        state.cooldowns_ms = stored.cooldowns_ms;
        state.chains = stored.chains;
        state.daily_rotation = stored.daily_rotation;
        state.weekly_rotation = stored.weekly_rotation;
        state.daily_rotation_count = stored.daily_rotation_count;
        state.weekly_rotation_count = stored.weekly_rotation_count;
        state.revision = state.revision.saturating_add(1);
        Ok(true)
    }

    /// Atomically persists quest state without holding the state mutex.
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

    pub fn register_quest(&self, definition: QuestDefinition) -> Result<(), QuestError> {
        validate_definition(&definition)?;
        {
            let mut state = self.lock();
            if state.quests.len() >= MAX_QUESTS {
                return Err(QuestError::TooManyQuests);
            }
            if state.quests.contains_key(&definition.id) {
                return Err(QuestError::DuplicateQuest);
            }
            state.quests.insert(definition.id.clone(), definition);
            state.revision = state.revision.saturating_add(1);
        }
        self.persist_state_async();
        Ok(())
    }

    /// Removes a quest definition and all player progress for it.
    pub fn remove_quest(&self, quest_id: &str) -> bool {
        let removed = {
            let mut state = self.lock();
            let removed = state.quests.remove(quest_id).is_some();
            if removed {
                for entries in state.progress.values_mut() {
                    entries.remove(quest_id);
                }
                state.progress.retain(|_, entries| !entries.is_empty());
                state.revision = state.revision.saturating_add(1);
            }
            removed
        };
        if removed {
            self.persist_state_async();
        }
        removed
    }

    /// Clears all quest progress for `player`, returning whether data existed.
    pub fn reset_player(&self, player: PlayerId) -> bool {
        let removed = {
            let mut state = self.lock();
            let removed = state.progress.remove(&player).is_some();
            if removed {
                state.revision = state.revision.saturating_add(1);
            }
            removed
        };
        if removed {
            self.persist_state_async();
        }
        removed
    }

    pub fn register_chain(&self, chain: QuestChainDefinition) -> Result<(), QuestError> {
        if chain.id.trim().is_empty() || chain.steps.is_empty() {
            return Err(QuestError::InvalidDefinition);
        }
        {
            let mut state = self.lock();
            if state.chains.iter().any(|existing| existing.id == chain.id) {
                return Err(QuestError::DuplicateQuest);
            }
            state.chains.push(chain);
            state.revision = state.revision.saturating_add(1);
        }
        self.persist_state_async();
        Ok(())
    }

    pub fn set_prerequisites(&self, quest_id: &str, prerequisites: Vec<String>) {
        {
            let mut state = self.lock();
            if prerequisites.is_empty() {
                state.prerequisites.remove(quest_id);
            } else {
                state
                    .prerequisites
                    .insert(quest_id.to_owned(), prerequisites);
            }
            state.revision = state.revision.saturating_add(1);
        }
        self.persist_state_async();
    }

    pub fn set_cooldown_ms(&self, quest_id: &str, cooldown_ms: u64) {
        {
            let mut state = self.lock();
            if cooldown_ms == 0 {
                state.cooldowns_ms.remove(quest_id);
            } else {
                state.cooldowns_ms.insert(quest_id.to_owned(), cooldown_ms);
            }
            state.revision = state.revision.saturating_add(1);
        }
        self.persist_state_async();
    }

    pub fn set_rotation(&self, period: QuestPeriod, quest_ids: Vec<String>, count: u32) {
        {
            let mut state = self.lock();
            match period {
                QuestPeriod::Daily => {
                    state.daily_rotation = quest_ids;
                    state.daily_rotation_count = count.min(32);
                }
                QuestPeriod::Weekly => {
                    state.weekly_rotation = quest_ids;
                    state.weekly_rotation_count = count.min(32);
                }
            }
            state.revision = state.revision.saturating_add(1);
        }
        self.persist_state_async();
    }

    fn synced_entry(
        quest: &QuestDefinition,
        existing: Option<&ProgressEntry>,
        now_ms: u64,
    ) -> ProgressEntry {
        let index = quest.period.index(now_ms);
        match existing {
            Some(entry) if entry.period_index == index => entry.clone(),
            _ => ProgressEntry {
                progress: 0,
                completed: false,
                claimed: false,
                period_index: index,
            },
        }
    }

    fn rotation_active(
        pool: &[String],
        count: u32,
        period: QuestPeriod,
        now_ms: u64,
    ) -> Option<BTreeSet<String>> {
        if pool.is_empty() || count == 0 {
            return None;
        }
        let take = (count as usize).min(pool.len());
        let start = ((period.index(now_ms) as usize).saturating_mul(take)) % pool.len();
        let mut active = BTreeSet::new();
        for offset in 0..take {
            if let Some(id) = pool.get((start + offset) % pool.len()) {
                active.insert(id.clone());
            }
        }
        Some(active)
    }

    fn is_quest_active(state: &QuestsState, quest: &QuestDefinition, now_ms: u64) -> bool {
        let rotation = match quest.period {
            QuestPeriod::Daily => Self::rotation_active(
                &state.daily_rotation,
                state.daily_rotation_count,
                QuestPeriod::Daily,
                now_ms,
            ),
            QuestPeriod::Weekly => Self::rotation_active(
                &state.weekly_rotation,
                state.weekly_rotation_count,
                QuestPeriod::Weekly,
                now_ms,
            ),
        };
        rotation.is_none_or(|active| active.contains(&quest.id))
    }

    fn is_quest_locked(state: &QuestsState, player: PlayerId, quest_id: &str) -> bool {
        if let Some(prereqs) = state.prerequisites.get(quest_id) {
            let completed = state.completed_quests.get(&player);
            for prereq in prereqs {
                if !completed.is_some_and(|set| set.contains(prereq)) {
                    return true;
                }
            }
        }
        for chain in &state.chains {
            if let Some(index) = chain.steps.iter().position(|step| step == quest_id) {
                if index > 0 {
                    let previous = &chain.steps[index - 1];
                    if !state
                        .completed_quests
                        .get(&player)
                        .is_some_and(|set| set.contains(previous))
                    {
                        return true;
                    }
                }
                break;
            }
        }
        false
    }

    /// Records one objective event for `player`, advancing matching quests.
    pub fn record_event(
        &self,
        player: PlayerId,
        kind: QuestKind,
        target: &str,
    ) -> Vec<PlayerQuestView> {
        let now_ms = self.now();
        let updated = {
            let mut state = self.lock();
            let quests = state.quests.clone();
            let mut entries = state.progress.remove(&player).unwrap_or_default();
            let mut updated = Vec::new();
            let matching: Vec<QuestDefinition> = quests
                .values()
                .filter(|quest| {
                    quest.matches(kind, target)
                        && Self::is_quest_active(&state, quest, now_ms)
                        && !Self::is_quest_locked(&state, player, &quest.id)
                })
                .cloned()
                .collect();
            for quest in &matching {
                let existing = entries.get(&quest.id).cloned();
                let mut entry = Self::synced_entry(quest, existing.as_ref(), now_ms);
                if !entry.completed {
                    entry.progress = entry.progress.saturating_add(1).min(quest.amount);
                    if entry.progress >= quest.amount {
                        entry.completed = true;
                        state.completions = state.completions.saturating_add(1);
                    }
                }
                entries.insert(quest.id.clone(), entry.clone());
                updated.push(view_for(quest, &entry));
            }
            if !updated.is_empty() {
                state.events_recorded = state.events_recorded.saturating_add(1);
                state.revision = state.revision.saturating_add(1);
            }
            if !entries.is_empty() {
                state.progress.insert(player, entries);
            }
            updated
        };
        if !updated.is_empty() {
            self.persist_state_async();
        }
        updated
    }

    #[must_use]
    pub fn quests_for(&self, player: PlayerId) -> Vec<PlayerQuestView> {
        let now_ms = self.now();
        let state = self.lock();
        let entries = state.progress.get(&player);
        state
            .quests
            .values()
            .filter(|quest| Self::is_quest_active(&state, quest, now_ms))
            .map(|quest| {
                let existing = entries.and_then(|map| map.get(&quest.id));
                let entry = Self::synced_entry(quest, existing, now_ms);
                view_for(quest, &entry)
            })
            .collect()
    }

    pub fn claim(&self, player: PlayerId, quest_id: &str) -> Result<ClaimReward, QuestError> {
        let now_ms = self.now();
        let reward = {
            let mut state = self.lock();
            let quest = state
                .quests
                .get(quest_id)
                .cloned()
                .ok_or(QuestError::UnknownQuest)?;
            if !Self::is_quest_active(&state, &quest, now_ms) {
                return Err(QuestError::QuestNotActive);
            }
            if Self::is_quest_locked(&state, player, quest_id) {
                return Err(QuestError::PrerequisiteMissing);
            }
            if let Some(cooldown) = state.cooldowns_ms.get(quest_id).copied()
                && cooldown > 0
                && let Some(last) = state
                    .last_claim
                    .get(&player)
                    .and_then(|entries| entries.get(quest_id))
                    .copied()
            {
                let ready_at = last.saturating_add(cooldown);
                if now_ms < ready_at {
                    return Err(QuestError::OnCooldown(ready_at.saturating_sub(now_ms)));
                }
            }
            let mut entries = state.progress.remove(&player).unwrap_or_default();
            let existing = entries.get(quest_id).cloned();
            let mut entry = Self::synced_entry(&quest, existing.as_ref(), now_ms);
            if entry.claimed {
                state.progress.insert(player, entries);
                return Err(QuestError::AlreadyClaimed);
            }
            if !entry.completed {
                state.progress.insert(player, entries);
                return Err(QuestError::NotCompleted);
            }
            entry.claimed = true;
            entries.insert(quest_id.to_owned(), entry);
            state.progress.insert(player, entries);
            state
                .completed_quests
                .entry(player)
                .or_default()
                .insert(quest_id.to_owned());
            state
                .last_claim
                .entry(player)
                .or_default()
                .insert(quest_id.to_owned(), now_ms);

            let completed_chain = state.chains.iter().find_map(|chain| {
                if chain.steps.last().is_some_and(|last| last == quest_id) {
                    let all_steps_done = state
                        .completed_quests
                        .get(&player)
                        .is_some_and(|set| chain.steps.iter().all(|step| set.contains(step)));
                    let already_done = state
                        .completed_chains
                        .get(&player)
                        .is_some_and(|set| set.contains(&chain.id));
                    if all_steps_done && !already_done {
                        return Some((chain.id.clone(), chain.reward_coins, chain.reward_xp));
                    }
                }
                None
            });
            let mut chain_id = None;
            let mut chain_coins = 0u64;
            let mut chain_xp = 0u64;
            if let Some((id, coins, xp)) = completed_chain {
                state
                    .completed_chains
                    .entry(player)
                    .or_default()
                    .insert(id.clone());
                state.chain_completions = state.chain_completions.saturating_add(1);
                chain_id = Some(id);
                chain_coins = coins;
                chain_xp = xp;
            }
            let coins = quest.reward_coins.saturating_add(chain_coins);
            let xp = quest.reward_xp.saturating_add(chain_xp);
            state.claims = state.claims.saturating_add(1);
            state.coins_awarded = state.coins_awarded.saturating_add(coins);
            state.xp_awarded = state.xp_awarded.saturating_add(xp);
            state.revision = state.revision.saturating_add(1);
            ClaimReward {
                quest_id: quest.id,
                coins,
                xp,
                chain_id,
                chain_coins,
                chain_xp,
            }
        };
        self.persist_state_async();
        Ok(reward)
    }

    /// Records an objective for `player` and shares it with online party members.
    pub fn record_event_shared(
        &self,
        player: PlayerId,
        kind: QuestKind,
        target: &str,
        online: &[PlayerId],
    ) -> Vec<(PlayerId, Vec<PlayerQuestView>)> {
        let recipients: Vec<PlayerId> = {
            let state = self.lock();
            let mut recipients = vec![player];
            if let Some(leader) = Self::party_of_locked(&state, player)
                && let Some(members) = state.parties.get(&leader)
            {
                for member in members {
                    if *member != player && online.contains(member) {
                        recipients.push(*member);
                    }
                }
            }
            recipients
        };
        let mut results = Vec::with_capacity(recipients.len());
        for recipient in recipients {
            let updated = self.record_event(recipient, kind, target);
            if recipient != player && !updated.is_empty() {
                let mut state = self.lock();
                state.party_progress_shared = state.party_progress_shared.saturating_add(1);
                state.revision = state.revision.saturating_add(1);
                drop(state);
                self.persist_state_async();
            }
            results.push((recipient, updated));
        }
        results
    }

    #[must_use]
    pub fn completed_quest_count(&self, player: PlayerId) -> usize {
        self.lock()
            .completed_quests
            .get(&player)
            .map(BTreeSet::len)
            .unwrap_or(0)
    }

    #[must_use]
    pub fn chain_progress(&self, player: PlayerId) -> Vec<ChainProgressView> {
        let state = self.lock();
        let completed = state.completed_quests.get(&player);
        state
            .chains
            .iter()
            .map(|chain| {
                let mut current_step = 0usize;
                for step in &chain.steps {
                    if completed.is_some_and(|set| set.contains(step)) {
                        current_step += 1;
                    } else {
                        break;
                    }
                }
                let completed = current_step >= chain.steps.len();
                ChainProgressView {
                    id: chain.id.clone(),
                    name: chain.name.clone(),
                    steps: chain.steps.clone(),
                    current_step: current_step.min(chain.steps.len()),
                    completed,
                }
            })
            .collect()
    }

    fn party_of_locked(state: &QuestsState, player: PlayerId) -> Option<PlayerId> {
        state
            .parties
            .iter()
            .find(|(_, members)| members.contains(&player))
            .map(|(leader, _)| *leader)
    }

    #[must_use]
    pub fn party_of(&self, player: PlayerId) -> Option<PlayerId> {
        let state = self.lock();
        Self::party_of_locked(&state, player)
    }

    #[must_use]
    pub fn party_members(&self, player: PlayerId) -> Vec<PlayerId> {
        let state = self.lock();
        Self::party_of_locked(&state, player)
            .and_then(|leader| state.parties.get(&leader))
            .map(|members| members.iter().copied().collect())
            .unwrap_or_default()
    }

    pub fn create_party(&self, leader: PlayerId) -> Result<(), QuestError> {
        {
            let mut state = self.lock();
            if Self::party_of_locked(&state, leader).is_some() {
                return Err(QuestError::AlreadyInParty);
            }
            let mut members = BTreeSet::new();
            members.insert(leader);
            state.parties.insert(leader, members);
            state.revision = state.revision.saturating_add(1);
        }
        self.persist_state_async();
        Ok(())
    }

    pub fn join_party(&self, leader: PlayerId, member: PlayerId) -> Result<(), QuestError> {
        {
            let mut state = self.lock();
            if member == leader {
                return Err(QuestError::AlreadyInParty);
            }
            if Self::party_of_locked(&state, member).is_some() {
                return Err(QuestError::AlreadyInParty);
            }
            let Some(members) = state.parties.get_mut(&leader) else {
                return Err(QuestError::NotInParty);
            };
            if members.len() >= MAX_PARTY_SIZE {
                return Err(QuestError::PartyFull);
            }
            members.insert(member);
            state.revision = state.revision.saturating_add(1);
        }
        self.persist_state_async();
        Ok(())
    }

    pub fn leave_party(&self, player: PlayerId) -> bool {
        let removed = {
            let mut state = self.lock();
            let Some(leader) = Self::party_of_locked(&state, player) else {
                return false;
            };
            let Some(members) = state.parties.get_mut(&leader) else {
                return false;
            };
            members.remove(&player);
            if members.is_empty() {
                state.parties.remove(&leader);
            } else if leader == player {
                let new_leader = members.iter().next().copied().unwrap_or(player);
                let remaining = state.parties.remove(&leader).unwrap_or_default();
                state.parties.insert(new_leader, remaining);
            }
            state.revision = state.revision.saturating_add(1);
            true
        };
        self.persist_state_async();
        removed
    }

    #[must_use]
    pub fn panel_snapshot(&self) -> QuestsPanelSnapshot {
        let state = self.lock();
        let daily = state
            .quests
            .values()
            .filter(|quest| quest.period == QuestPeriod::Daily)
            .count();
        let weekly = state.quests.len() - daily;
        QuestsPanelSnapshot {
            plugin: PLUGIN_NAME.to_owned(),
            quests: state.quests.len(),
            daily_quests: daily,
            weekly_quests: weekly,
            players: state.progress.len(),
            events_recorded: state.events_recorded,
            completions: state.completions,
            claims: state.claims,
            coins_awarded: state.coins_awarded,
            xp_awarded: state.xp_awarded,
            chains: state.chains.len(),
            chain_completions: state.chain_completions,
            parties: state.parties.len(),
            party_progress_shared: state.party_progress_shared,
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
        let lines: Vec<String> = state
            .quests
            .values()
            .map(|quest| {
                format!(
                    "{} [{}] {} {} {} x{} ({} coins, {} xp)",
                    quest.name,
                    quest.period.name(),
                    quest.kind.name(),
                    quest.target,
                    quest.amount,
                    quest.amount,
                    quest.reward_coins,
                    quest.reward_xp
                )
            })
            .collect();
        PanelDescriptor::new(PLUGIN_NAME, Component::text("Sunrise Quests"))
            .with_revision(state.revision)
            .with_widgets(vec![
                PanelWidget::metric("quests", snapshot.quests as f64),
                PanelWidget::metric("players", snapshot.players as f64),
                PanelWidget::metric("completions", snapshot.completions as f64),
                PanelWidget::metric("claims", snapshot.claims as f64),
                PanelWidget::metric("coins_awarded", snapshot.coins_awarded as f64),
                PanelWidget::metric("chains", snapshot.chains as f64),
                PanelWidget::metric("chain_completions", snapshot.chain_completions as f64),
                PanelWidget::metric("parties", snapshot.parties as f64),
                PanelWidget::log(lines),
            ])
    }
}

impl Default for QuestsService {
    fn default() -> Self {
        Self::new()
    }
}

fn view_for(quest: &QuestDefinition, entry: &ProgressEntry) -> PlayerQuestView {
    PlayerQuestView {
        id: quest.id.clone(),
        name: quest.name.clone(),
        kind: quest.kind,
        target: quest.target.clone(),
        period: quest.period,
        progress: entry.progress,
        amount: quest.amount,
        completed: entry.completed,
        claimed: entry.claimed,
        reward_coins: quest.reward_coins,
        reward_xp: quest.reward_xp,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct QuestsPanelSnapshot {
    pub plugin: String,
    pub quests: usize,
    pub daily_quests: usize,
    pub weekly_quests: usize,
    pub players: usize,
    pub events_recorded: u64,
    pub completions: u64,
    pub claims: u64,
    pub coins_awarded: u64,
    pub xp_awarded: u64,
    pub chains: usize,
    pub chain_completions: u64,
    pub parties: usize,
    pub party_progress_shared: u64,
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

pub struct SunriseQuestsPlugin {
    meta: PluginMeta,
    service: Arc<QuestsService>,
}

impl SunriseQuestsPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self::with_service(Arc::new(QuestsService::new()))
    }

    #[must_use]
    pub fn with_service(service: Arc<QuestsService>) -> Self {
        Self {
            meta: plugin_meta(),
            service,
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<QuestsService> {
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

impl Default for SunriseQuestsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

fn apply_payout(
    service: &QuestsService,
    server: &mut dyn ServerContext,
    player: PlayerId,
    reward: &ClaimReward,
) {
    if !service.config().payout_enabled {
        return;
    }
    if reward.coins > 0
        && let Some(provider) = server.services().get::<Arc<dyn EconomyProvider>>()
    {
        let _ = provider.deposit(player, reward.coins as f64);
    }
    if reward.xp > 0 {
        let xp = u32::try_from(reward.xp).unwrap_or(u32::MAX);
        let _ = server.with_player(player, &mut |target| {
            target.set_total_experience(target.total_experience().saturating_add(xp));
        });
    }
}

fn handle_quests_command(
    service: &QuestsService,
    ctx: &CommandContext<'_>,
    server: &mut dyn ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(player) = ctx.actor.player_id() else {
        let message = format!("{QUESTS_PREFIX} Player-only command.");
        sink.send_message(&message);
        return CommandResult::Error(message);
    };
    match ctx.args.first().map(String::as_str) {
        None | Some("list") => {
            let quests = service.quests_for(player);
            if quests.is_empty() {
                let message = format!("{QUESTS_PREFIX} No quests are configured.");
                sink.send_message(&message);
                return CommandResult::Ok(Some(message));
            }
            let lines: Vec<String> = quests
                .iter()
                .map(|quest| {
                    let status = if quest.claimed {
                        "claimed"
                    } else if quest.completed {
                        "ready"
                    } else {
                        "active"
                    };
                    format!(
                        "{} [{status}] {}/{} ({}, {})",
                        quest.id, quest.progress, quest.amount, quest.period, quest.name
                    )
                })
                .collect();
            let message = format!("{QUESTS_PREFIX} Quests: {}", lines.join(" | "));
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some("claim") => {
            let Some(quest_id) = ctx.args.get(1) else {
                return CommandResult::Usage("/quests claim <quest_id>".to_owned());
            };
            match service.claim(player, quest_id) {
                Ok(reward) => {
                    apply_payout(service, server, player, &reward);
                    let message = format!(
                        "{QUESTS_PREFIX} Claimed {}: {} coins and {} xp.",
                        reward.quest_id, reward.coins, reward.xp
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{QUESTS_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        Some("chains") => {
            let chains = service.chain_progress(player);
            let message = if chains.is_empty() {
                format!("{QUESTS_PREFIX} No quest chains are configured.")
            } else {
                let lines: Vec<String> = chains
                    .iter()
                    .map(|chain| {
                        format!(
                            "{} {}/{} [{}]",
                            chain.id,
                            chain.current_step,
                            chain.steps.len(),
                            if chain.completed { "done" } else { "active" }
                        )
                    })
                    .collect();
                format!("{QUESTS_PREFIX} Chains: {}", lines.join(" | "))
            };
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some(other) => {
            let message = format!("{QUESTS_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&message);
            CommandResult::Usage(message)
        }
    }
}

fn handle_questparty_command(
    service: &QuestsService,
    ctx: &CommandContext<'_>,
    server: &mut dyn ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(player) = ctx.actor.player_id() else {
        let message = format!("{QUESTS_PREFIX} Player-only command.");
        sink.send_message(&message);
        return CommandResult::Error(message);
    };
    let result = match ctx.args.first().map(String::as_str) {
        None | Some("info") => {
            let members = service.party_members(player);
            let message = if members.is_empty() {
                format!("{QUESTS_PREFIX} You are not in a party.")
            } else {
                let names: Vec<String> = members.iter().map(ToString::to_string).collect();
                format!("{QUESTS_PREFIX} Party members: {}", names.join(", "))
            };
            sink.send_message(&message);
            return CommandResult::Ok(Some(message));
        }
        Some("create") => service
            .create_party(player)
            .map(|()| format!("{QUESTS_PREFIX} Party created.")),
        Some("join") => {
            let Some(raw) = ctx.args.get(1) else {
                return CommandResult::Usage("/questparty join <player>".to_owned());
            };
            let Some(target) = resolve_player(server, raw) else {
                let message = format!("{QUESTS_PREFIX} Unknown player '{raw}'.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let leader = service.party_of(target).unwrap_or(target);
            service
                .join_party(leader, player)
                .map(|()| format!("{QUESTS_PREFIX} Joined the party of {leader}."))
        }
        Some("leave") => {
            if service.leave_party(player) {
                Ok(format!("{QUESTS_PREFIX} Left your party."))
            } else {
                Err(QuestError::NotInParty)
            }
        }
        Some(other) => {
            let message = format!("{QUESTS_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&message);
            return CommandResult::Usage(message);
        }
    };
    match result {
        Ok(message) => {
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Err(err) => {
            let message = format!("{QUESTS_PREFIX} {err}");
            sink.send_message(&message);
            CommandResult::Error(message)
        }
    }
}

fn resolve_player(
    server: &dyn sunrise_plugin_sdk::prelude::ServerContext,
    raw: &str,
) -> Option<PlayerId> {
    server
        .player_by_name(raw)
        .or_else(|| server.offline_player_by_name(raw).map(|player| player.id()))
}

fn handle_quests_admin_command(
    service: &QuestsService,
    ctx: &CommandContext<'_>,
    server: &mut dyn sunrise_plugin_sdk::prelude::ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(sub) = ctx.args.first().map(String::as_str) else {
        let usage = format!("{QUESTS_PREFIX} Usage: /questsadmin <reload|add|remove|reset|status>");
        sink.send_message(&usage);
        return CommandResult::Usage(usage);
    };
    match sub {
        "reload" => {
            let store =
                sunrise_plugin_sdk::config::ScopedConfigStore::new(server.config(), PLUGIN_NAME);
            match service.reload_config(&store) {
                Ok(config) => {
                    let message = format!(
                        "{QUESTS_PREFIX} Config reloaded: quests={} payout={}",
                        config.quests.len(),
                        config.payout_enabled
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{QUESTS_PREFIX} Reload failed: {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "add" => {
            let Some(id) = ctx.args.get(1).cloned() else {
                return CommandResult::Usage(
                    "/questsadmin add <id> <kind> <target> <amount> <daily|weekly> <coins> <xp>"
                        .to_owned(),
                );
            };
            let (
                Some(kind_raw),
                Some(target),
                Some(amount_raw),
                Some(period_raw),
                Some(coins_raw),
                Some(xp_raw),
            ) = (
                ctx.args.get(2),
                ctx.args.get(3),
                ctx.args.get(4),
                ctx.args.get(5),
                ctx.args.get(6),
                ctx.args.get(7),
            )
            else {
                return CommandResult::Usage(
                    "/questsadmin add <id> <kind> <target> <amount> <daily|weekly> <coins> <xp>"
                        .to_owned(),
                );
            };
            let Some(kind) = QuestKind::parse(kind_raw) else {
                let message = format!("{QUESTS_PREFIX} Unknown quest kind '{kind_raw}'.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let Some(period) = QuestPeriod::parse(period_raw) else {
                let message = format!("{QUESTS_PREFIX} Unknown quest period '{period_raw}'.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let (Ok(amount), Ok(reward_coins), Ok(reward_xp)) = (
                amount_raw.parse::<u32>(),
                coins_raw.parse::<u64>(),
                xp_raw.parse::<u64>(),
            ) else {
                let message = format!("{QUESTS_PREFIX} Invalid numeric quest field.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let definition = QuestDefinition {
                id: id.clone(),
                name: id.clone(),
                kind,
                target: target.clone(),
                amount,
                period,
                reward_coins,
                reward_xp,
            };
            match service.register_quest(definition) {
                Ok(()) => {
                    let message = format!(
                        "{QUESTS_PREFIX} Registered quest {id} ({} {} x{}).",
                        kind.name(),
                        target,
                        amount
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{QUESTS_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "remove" => {
            let Some(quest_id) = ctx.args.get(1) else {
                return CommandResult::Usage("/questsadmin remove <id>".to_owned());
            };
            if service.remove_quest(quest_id) {
                let message = format!("{QUESTS_PREFIX} Removed quest {quest_id}.");
                sink.send_message(&message);
                CommandResult::Ok(Some(message))
            } else {
                let message = format!("{QUESTS_PREFIX} Unknown quest '{quest_id}'.");
                sink.send_message(&message);
                CommandResult::Error(message)
            }
        }
        "reset" => {
            let Some(raw_player) = ctx.args.get(1) else {
                return CommandResult::Usage("/questsadmin reset <player>".to_owned());
            };
            let Some(player) = resolve_player(server, raw_player) else {
                let message = format!("{QUESTS_PREFIX} Unknown player '{raw_player}'.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let removed = service.reset_player(player);
            let message = if removed {
                format!("{QUESTS_PREFIX} Reset quest progress for {raw_player}.")
            } else {
                format!("{QUESTS_PREFIX} {raw_player} had no quest progress.")
            };
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "status" => {
            let snapshot = service.panel_snapshot();
            let message = format!(
                "{QUESTS_PREFIX} quests={} players={} events={} completions={} claims={} coins={} xp={}",
                snapshot.quests,
                snapshot.players,
                snapshot.events_recorded,
                snapshot.completions,
                snapshot.claims,
                snapshot.coins_awarded,
                snapshot.xp_awarded
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        other => {
            let usage = format!("{QUESTS_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&usage);
            CommandResult::Usage(usage)
        }
    }
}

fn register_commands(ctx: &mut PluginContext<'_>, service: Arc<QuestsService>) -> SdkResult<()> {
    let quests_service = Arc::clone(&service);
    ctx.register_command(
        CommandSpec::new("quests")
            .description("View and claim daily and weekly quests")
            .usage("/quests <list|claim|chains>")
            .subcommand(CommandSpec::new("list"))
            .subcommand(CommandSpec::new("claim").arg(ArgSpec::required("quest_id")))
            .subcommand(CommandSpec::new("chains")),
        Box::new(move |command_ctx, server, sink| {
            handle_quests_command(&quests_service, command_ctx, server, sink)
        }),
    )?;
    let party_service = Arc::clone(&service);
    ctx.register_command(
        CommandSpec::new("questparty")
            .description("Manage your shared-progress quest party")
            .usage("/questparty <create|join|leave|info>")
            .subcommand(CommandSpec::new("create"))
            .subcommand(
                CommandSpec::new("join")
                    .arg(ArgSpec::required("player").with_type(ArgumentType::Word)),
            )
            .subcommand(CommandSpec::new("leave"))
            .subcommand(CommandSpec::new("info")),
        Box::new(move |command_ctx, server, sink| {
            handle_questparty_command(&party_service, command_ctx, server, sink)
        }),
    )?;
    let admin_service = Arc::clone(&service);
    ctx.register_command(
        CommandSpec::new("questsadmin")
            .permission(ADMIN_PERMISSION)
            .description("Manage quest definitions and player progress")
            .usage("/questsadmin <reload|add|remove|reset|status>")
            .subcommand(CommandSpec::new("reload"))
            .subcommand(
                CommandSpec::new("add")
                    .arg(ArgSpec::required("id").with_type(ArgumentType::Word))
                    .arg(ArgSpec::required("kind").with_type(ArgumentType::Word))
                    .arg(ArgSpec::required("target").with_type(ArgumentType::Word))
                    .arg(ArgSpec::required("amount"))
                    .arg(ArgSpec::required("period").with_type(ArgumentType::Word))
                    .arg(ArgSpec::required("coins"))
                    .arg(ArgSpec::required("xp")),
            )
            .subcommand(
                CommandSpec::new("remove")
                    .arg(ArgSpec::required("id").with_type(ArgumentType::Word)),
            )
            .subcommand(
                CommandSpec::new("reset")
                    .arg(ArgSpec::required("player").with_type(ArgumentType::Word)),
            )
            .subcommand(CommandSpec::new("status")),
        Box::new(move |command_ctx, server, sink| {
            handle_quests_admin_command(&admin_service, command_ctx, server, sink)
        }),
    )?;
    Ok(())
}

fn register_events(ctx: &mut PluginContext<'_>, service: Arc<QuestsService>) {
    let break_service = Arc::clone(&service);
    ctx.subscribe::<BlockBreakEvent>(EventPriority::Normal, move |event, server| {
        if event.cancelled {
            return;
        }
        let key = event.block.material.key().key().to_owned();
        let online = server.online_player_ids();
        let _ = break_service.record_event_shared(event.player, QuestKind::Break, &key, &online);
    });
    let craft_service = Arc::clone(&service);
    ctx.subscribe::<CraftItemEvent>(EventPriority::Normal, move |event, server| {
        if event.cancelled {
            return;
        }
        let key = event
            .result
            .as_ref()
            .map(|item| item.material.key().key().to_owned())
            .unwrap_or_else(|| event.recipe_key.key().to_owned());
        let online = server.online_player_ids();
        let _ = craft_service.record_event_shared(event.player, QuestKind::Craft, &key, &online);
    });
    let kill_service = Arc::clone(&service);
    ctx.subscribe::<EntityDamageByEntityEvent>(EventPriority::Normal, move |event, server| {
        if event.cancelled {
            return;
        }
        let Some(player) = server.player_by_entity(event.damager_id) else {
            return;
        };
        let online = server.online_player_ids();
        let _ = kill_service.record_event_shared(player, QuestKind::Kill, "mob", &online);
    });
    ctx.subscribe::<PlayerChangedWorldEvent>(EventPriority::Normal, move |event, server| {
        let target = event.to.as_str().to_owned();
        let online = server.online_player_ids();
        let _ = service.record_event_shared(event.player, QuestKind::Visit, &target, &online);
    });
}
impl Plugin for SunriseQuestsPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let config_result = {
            let store = ctx.config();
            let loaded = load_config(&store);
            if !store.exists(CONFIG_PATH) {
                let config = QuestsConfig::default();
                save_config(&store, &config)?;
                Ok(config)
            } else {
                loaded
            }
        };
        let config = match config_result {
            Ok(config) => config,
            Err(err) => {
                ctx.logger().warn(
                    PLUGIN_NAME,
                    &format!("failed to load config, using defaults: {err}"),
                );
                QuestsConfig::default()
            }
        };
        self.service.set_data_dir(ctx.data_dir());
        if let Err(err) = self.service.load_state() {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to load state: {err}"));
        }
        if let Err(err) = self.service.apply_config(config) {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("invalid quest config: {err}"));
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

    trait TestResultExt<T, E> {
        fn unwrap_err_ok(self) -> E;
    }

    impl<T, E: fmt::Display> TestResultExt<T, E> for Result<T, E> {
        fn unwrap_err_ok(self) -> E {
            match self {
                Ok(_) => panic!("expected an error, got Ok"),
                Err(err) => err,
            }
        }
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    use sunrise_plugin_sdk::config::MemoryConfigStore;
    use sunrise_plugin_sdk::event::dispatch_event;
    use sunrise_plugin_sdk::events::block::BlockBreakEvent;
    use sunrise_plugin_sdk::identity::WorldId;
    use sunrise_plugin_sdk::item::MaterialId;
    use sunrise_plugin_sdk::live_host::LiveServerHost;
    use sunrise_plugin_sdk::manager::{PluginManager, PluginState};
    use sunrise_plugin_sdk::player::{MockPlayer, Player};
    use sunrise_plugin_sdk::spatial::{BlockPos, Location};
    use sunrise_plugin_sdk::world::BlockState;

    fn ok<T, E: fmt::Display>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("unexpected error: {err}"),
        }
    }

    fn temp_data_dir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("sunrise-quests-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    struct MemoryEconomy {
        balances: Mutex<BTreeMap<PlayerId, f64>>,
    }

    impl MemoryEconomy {
        fn new() -> Self {
            Self {
                balances: Mutex::new(BTreeMap::new()),
            }
        }

        fn balance_of(&self, player: PlayerId) -> f64 {
            self.balances
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&player)
                .copied()
                .unwrap_or(0.0)
        }
    }

    impl EconomyProvider for MemoryEconomy {
        fn currency_name(&self) -> &str {
            "coins"
        }

        fn balance(&self, player: PlayerId) -> f64 {
            self.balance_of(player)
        }

        fn deposit(&self, player: PlayerId, amount: f64) -> SdkResult<f64> {
            let mut balances = self.balances.lock().unwrap_or_else(PoisonError::into_inner);
            let entry = balances.entry(player).or_insert(0.0);
            *entry += amount;
            Ok(*entry)
        }

        fn withdraw(&self, player: PlayerId, amount: f64) -> SdkResult<f64> {
            let mut balances = self.balances.lock().unwrap_or_else(PoisonError::into_inner);
            let entry = balances.entry(player).or_insert(0.0);
            *entry -= amount;
            Ok(*entry)
        }

        fn has(&self, player: PlayerId, amount: f64) -> bool {
            self.balance_of(player) >= amount
        }
    }

    fn definition(id: &str, kind: QuestKind, period: QuestPeriod) -> QuestDefinition {
        QuestDefinition {
            id: id.to_owned(),
            name: format!("Quest {id}"),
            kind,
            target: "*".to_owned(),
            amount: 2,
            period,
            reward_coins: 50,
            reward_xp: 25,
        }
    }

    #[test]
    fn register_validation() {
        let service = QuestsService::new();
        assert_eq!(
            service
                .register_quest(QuestDefinition {
                    id: "bad id".to_owned(),
                    ..definition("x", QuestKind::Break, QuestPeriod::Daily)
                })
                .unwrap_err_ok(),
            QuestError::InvalidDefinition
        );
        assert_eq!(
            service
                .register_quest(QuestDefinition {
                    reward_coins: 0,
                    reward_xp: 0,
                    ..definition("free", QuestKind::Break, QuestPeriod::Daily)
                })
                .unwrap_err_ok(),
            QuestError::InvalidDefinition
        );
        ok(service.register_quest(definition("mine", QuestKind::Break, QuestPeriod::Daily)));
        assert_eq!(
            service
                .register_quest(definition("mine", QuestKind::Break, QuestPeriod::Daily))
                .unwrap_err_ok(),
            QuestError::DuplicateQuest
        );
    }

    #[test]
    fn progress_completion_and_claim_once() {
        let now = Arc::new(AtomicU64::new(1_000));
        let clock_now = Arc::clone(&now);
        let service = QuestsService::with_clock(Arc::new(move || clock_now.load(Ordering::SeqCst)));
        ok(service.register_quest(definition("mine", QuestKind::Break, QuestPeriod::Daily)));
        ok(service.register_quest(QuestDefinition {
            id: "hit".to_owned(),
            target: "stone".to_owned(),
            ..definition("hit", QuestKind::Break, QuestPeriod::Daily)
        }));
        let player = PlayerId::new(3);
        let updated = service.record_event(player, QuestKind::Break, "dirt");
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].progress, 1);
        assert!(!updated[0].completed);
        assert_eq!(
            service
                .record_event(player, QuestKind::Kill, "zombie")
                .len(),
            0
        );

        assert_eq!(
            service.claim(player, "mine").unwrap_err_ok(),
            QuestError::NotCompleted
        );
        let updated = service.record_event(player, QuestKind::Break, "stone");
        let mine = updated.iter().find(|quest| quest.id == "mine");
        assert!(mine.is_some_and(|quest| quest.completed));
        let hit = updated.iter().find(|quest| quest.id == "hit");
        assert_eq!(hit.map(|quest| quest.progress), Some(1));

        let reward = ok(service.claim(player, "mine"));
        assert_eq!(reward.coins, 50);
        assert_eq!(reward.xp, 25);
        assert_eq!(
            service.claim(player, "mine").unwrap_err_ok(),
            QuestError::AlreadyClaimed
        );
        assert_eq!(
            service.claim(player, "missing").unwrap_err_ok(),
            QuestError::UnknownQuest
        );
        assert_eq!(service.quests_for(player).len(), 2);
        assert_eq!(service.panel_snapshot().claims, 1);
    }

    #[test]
    fn daily_and_weekly_resets() {
        let now = Arc::new(AtomicU64::new(0));
        let clock_now = Arc::clone(&now);
        let service = QuestsService::with_clock(Arc::new(move || clock_now.load(Ordering::SeqCst)));
        ok(service.register_quest(QuestDefinition {
            amount: 1,
            ..definition("daily", QuestKind::Craft, QuestPeriod::Daily)
        }));
        ok(service.register_quest(QuestDefinition {
            amount: 1,
            ..definition("weekly", QuestKind::Visit, QuestPeriod::Weekly)
        }));
        let player = PlayerId::new(9);
        service.record_event(player, QuestKind::Craft, "torch");
        service.record_event(player, QuestKind::Visit, "spawn");
        ok(service.claim(player, "daily"));
        ok(service.claim(player, "weekly"));

        now.store(DAY_MS, Ordering::SeqCst);
        let quests = service.quests_for(player);
        let daily = quests.iter().find(|quest| quest.id == "daily");
        assert!(daily.is_some_and(|quest| quest.progress == 0 && !quest.claimed));
        let weekly = quests.iter().find(|quest| quest.id == "weekly");
        assert!(weekly.is_some_and(|quest| quest.claimed));

        now.store(WEEK_MS, Ordering::SeqCst);
        let quests = service.quests_for(player);
        let weekly = quests.iter().find(|quest| quest.id == "weekly");
        assert!(weekly.is_some_and(|quest| quest.progress == 0 && !quest.claimed));
    }

    #[test]
    fn snapshot_and_descriptor() {
        let service = QuestsService::new();
        ok(service.register_quest(definition("mine", QuestKind::Break, QuestPeriod::Daily)));
        ok(service.register_quest(definition("week", QuestKind::Kill, QuestPeriod::Weekly)));
        let player = PlayerId::new(1);
        service.record_event(player, QuestKind::Break, "stone");
        let snapshot = service.panel_snapshot();
        assert_eq!(snapshot.plugin, PLUGIN_NAME);
        assert_eq!(snapshot.quests, 2);
        assert_eq!(snapshot.daily_quests, 1);
        assert_eq!(snapshot.weekly_quests, 1);
        assert_eq!(snapshot.players, 1);
        let value: serde_json::Value = ok(serde_json::from_str(&service.panel_snapshot_json()));
        assert_eq!(value["plugin"], PLUGIN_NAME);
        let _ = format!("{:?}", service.panel_descriptor());
    }

    #[test]
    fn runtime_defs_config_and_payout() {
        let service = QuestsService::new();
        ok(service.register_quest(definition("mine", QuestKind::Break, QuestPeriod::Daily)));
        let player = PlayerId::new(4);
        service.record_event(player, QuestKind::Break, "stone");
        service.record_event(player, QuestKind::Break, "stone");
        let reward = ok(service.claim(player, "mine"));
        let mut host = LiveServerHost::new();
        let economy = Arc::new(MemoryEconomy::new());
        let provider: Arc<dyn EconomyProvider> = Arc::clone(&economy) as Arc<dyn EconomyProvider>;
        let owner = host.service_owner("tests");
        ok(host.services_mut().register(owner, Arc::new(provider)));
        let world = ok(WorldId::new("overworld"));
        host.server_mut().add_player(MockPlayer::new(
            player,
            "Alice",
            Location::at(world, 0.0, 64.0, 0.0),
        ));
        apply_payout(&service, &mut host, player, &reward);
        assert_eq!(economy.balance_of(player), 50.0);
        assert_eq!(
            host.server()
                .mock_player(player)
                .map(|p| p.total_experience())
                .unwrap_or(0),
            25
        );
        assert!(service.remove_quest("mine"));
        assert!(!service.remove_quest("mine"));
        assert!(!service.reset_player(player));
        let store = MemoryConfigStore::new();
        let config = QuestsConfig {
            quests: vec![QuestDefinition {
                id: "week".to_owned(),
                name: "Weekly".to_owned(),
                kind: QuestKind::Visit,
                target: "*".to_owned(),
                amount: 3,
                period: QuestPeriod::Weekly,
                reward_coins: 10,
                reward_xp: 5,
            }],
            payout_enabled: false,
            ..QuestsConfig::default()
        };
        ok(save_config(&store, &config));
        assert_eq!(ok(load_config(&store)), config);
        ok(service.reload_config(&store));
        assert_eq!(service.panel_snapshot().quests, 1);
    }

    #[test]
    fn crash_restart_restores_defs_progress_and_claims() {
        let dir =
            std::env::temp_dir().join(format!("sunrise-quests-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ok(std::fs::create_dir_all(&dir));
        let service = QuestsService::new();
        service.set_data_dir(dir.clone());
        ok(service.register_quest(QuestDefinition {
            amount: 1,
            ..definition("mine", QuestKind::Break, QuestPeriod::Daily)
        }));
        let player = PlayerId::new(7);
        service.record_event(player, QuestKind::Break, "stone");
        ok(service.claim(player, "mine"));
        ok(service.persist_state());

        let restarted = QuestsService::new();
        restarted.set_data_dir(dir.clone());
        assert!(ok(restarted.load_state()));
        assert_eq!(restarted.panel_snapshot().quests, 1);
        assert_eq!(restarted.panel_snapshot().claims, 1);
        let quests = restarted.quests_for(player);
        assert_eq!(quests.len(), 1);
        assert!(quests[0].claimed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn block_break_hook_advances_break_quest() {
        let dir = temp_data_dir("block_break_hook_advances_break_quest");
        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        let mut manager = PluginManager::new();
        let plugin = SunriseQuestsPlugin::new();
        let service = plugin.service();
        assert!(manager.register(Box::new(plugin)).is_ok());
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        ok(service.register_quest(QuestDefinition {
            id: "stone".to_owned(),
            name: "Break stone".to_owned(),
            kind: QuestKind::Break,
            target: "stone".to_owned(),
            amount: 3,
            period: QuestPeriod::Daily,
            reward_coins: 10,
            reward_xp: 5,
        }));
        let world = ok(WorldId::new("overworld"));
        let player = PlayerId::new(2);
        let mut event = BlockBreakEvent {
            pos: BlockPos::new(0, 64, 0),
            world,
            block: BlockState::new(MaterialId::vanilla("stone")),
            player,
            drop_items: true,
            exp_to_drop: 0,
            cancelled: false,
        };
        ok(dispatch_event(&mut host, &mut event));
        let quests = service.quests_for(player);
        assert_eq!(quests.len(), 1);
        assert_eq!(quests[0].progress, 1);
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chains_prerequisites_and_cooldowns() {
        let now = Arc::new(AtomicU64::new(0));
        let clock_now = Arc::clone(&now);
        let service = QuestsService::with_clock(Arc::new(move || clock_now.load(Ordering::SeqCst)));
        ok(service.register_quest(QuestDefinition {
            amount: 1,
            ..definition("step1", QuestKind::Break, QuestPeriod::Daily)
        }));
        ok(service.register_quest(QuestDefinition {
            amount: 1,
            ..definition("step2", QuestKind::Break, QuestPeriod::Daily)
        }));
        ok(service.register_quest(QuestDefinition {
            amount: 1,
            ..definition("locked", QuestKind::Break, QuestPeriod::Daily)
        }));
        ok(service.register_chain(QuestChainDefinition {
            id: "chain".to_owned(),
            name: "Chain".to_owned(),
            steps: vec!["step1".to_owned(), "step2".to_owned()],
            reward_coins: 100,
            reward_xp: 50,
        }));
        service.set_prerequisites("locked", vec!["step2".to_owned()]);
        service.set_cooldown_ms("step1", 5_000);
        let player = PlayerId::new(50);
        // step2 and locked cannot progress before prerequisites.
        service.record_event(player, QuestKind::Break, "stone");
        let views = service.quests_for(player);
        let step2 = views.iter().find(|quest| quest.id == "step2");
        assert!(step2.is_some_and(|quest| quest.progress == 0));
        let locked = views.iter().find(|quest| quest.id == "locked");
        assert!(locked.is_some_and(|quest| quest.progress == 0));
        ok(service.claim(player, "step1"));
        assert_eq!(
            service.claim(player, "step1").unwrap_err_ok(),
            QuestError::OnCooldown(5_000)
        );
        now.store(5_000, Ordering::SeqCst);
        service.record_event(player, QuestKind::Break, "stone");
        let reward = ok(service.claim(player, "step2"));
        assert_eq!(reward.chain_id.as_deref(), Some("chain"));
        assert_eq!(reward.coins, 150);
        assert_eq!(reward.xp, 75);
        assert!(service.chain_progress(player)[0].completed);
        assert_eq!(service.panel_snapshot().chain_completions, 1);
        assert_eq!(service.completed_quest_count(player), 2);
    }

    #[test]
    fn rotating_daily_and_weekly_quests() {
        let now = Arc::new(AtomicU64::new(0));
        let clock_now = Arc::clone(&now);
        let service = QuestsService::with_clock(Arc::new(move || clock_now.load(Ordering::SeqCst)));
        for id in ["d1", "d2", "d3"] {
            ok(service.register_quest(QuestDefinition {
                amount: 1,
                ..definition(id, QuestKind::Break, QuestPeriod::Daily)
            }));
        }
        ok(service.register_quest(QuestDefinition {
            amount: 1,
            ..definition("w1", QuestKind::Break, QuestPeriod::Weekly)
        }));
        service.set_rotation(
            QuestPeriod::Daily,
            vec!["d1".to_owned(), "d2".to_owned(), "d3".to_owned()],
            1,
        );
        let player = PlayerId::new(51);
        let day0: Vec<String> = service
            .quests_for(player)
            .into_iter()
            .map(|q| q.id)
            .collect();
        assert_eq!(day0, vec!["d1".to_owned(), "w1".to_owned()]);
        now.store(DAY_MS, Ordering::SeqCst);
        let day1: Vec<String> = service
            .quests_for(player)
            .into_iter()
            .map(|q| q.id)
            .collect();
        assert_eq!(day1, vec!["d2".to_owned(), "w1".to_owned()]);
        assert_eq!(
            service.claim(player, "d1").unwrap_err_ok(),
            QuestError::QuestNotActive
        );
    }

    #[test]
    fn shared_party_progress_and_management() {
        let service = QuestsService::new();
        ok(service.register_quest(definition("mine", QuestKind::Break, QuestPeriod::Daily)));
        let leader = PlayerId::new(60);
        let member = PlayerId::new(61);
        let outsider = PlayerId::new(62);
        ok(service.create_party(leader));
        ok(service.join_party(leader, member));
        assert_eq!(service.party_members(leader), vec![leader, member]);
        assert_eq!(
            service.create_party(leader),
            Err(QuestError::AlreadyInParty)
        );
        let results = service.record_event_shared(
            leader,
            QuestKind::Break,
            "stone",
            &[leader, member, outsider],
        );
        assert_eq!(results.len(), 2);
        assert_eq!(service.quests_for(member)[0].progress, 1);
        assert_eq!(service.quests_for(outsider)[0].progress, 0);
        assert_eq!(service.panel_snapshot().party_progress_shared, 1);
        assert!(service.leave_party(leader));
        assert_eq!(service.party_of(member), Some(member));
    }

    #[test]
    fn crash_restart_restores_chains_parties_and_rotation() {
        let dir = temp_data_dir("restart_chains");
        let service = QuestsService::new();
        service.set_data_dir(dir.clone());
        ok(service.register_quest(QuestDefinition {
            amount: 1,
            ..definition("step1", QuestKind::Break, QuestPeriod::Daily)
        }));
        ok(service.register_chain(QuestChainDefinition {
            id: "chain".to_owned(),
            name: "Chain".to_owned(),
            steps: vec!["step1".to_owned()],
            reward_coins: 10,
            reward_xp: 5,
        }));
        service.set_rotation(QuestPeriod::Daily, vec!["step1".to_owned()], 1);
        let player = PlayerId::new(70);
        let member = PlayerId::new(71);
        ok(service.create_party(player));
        ok(service.join_party(player, member));
        service.record_event(player, QuestKind::Break, "stone");
        ok(service.claim(player, "step1"));
        ok(service.persist_state());
        let restarted = QuestsService::new();
        restarted.set_data_dir(dir.clone());
        assert!(ok(restarted.load_state()));
        assert_eq!(restarted.party_members(player), vec![player, member]);
        assert_eq!(restarted.completed_quest_count(player), 1);
        assert!(restarted.chain_progress(player)[0].completed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enable_disable_round_trip() {
        let dir = temp_data_dir("roundtrip");
        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        let mut manager = PluginManager::new();
        assert!(
            manager
                .register(Box::new(SunriseQuestsPlugin::new()))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
