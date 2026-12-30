#![forbid(unsafe_code)]
//! `sunrise-skills`: RPG skills with XP curves, levels, and active/passive perks.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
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
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext};

pub const PLUGIN_NAME: &str = "sunrise-skills";
pub const ADMIN_PERMISSION: &str = "sunrise.skills.admin";
pub const CONFIG_PATH: &str = "skills.toml";
pub const STATE_FILE: &str = "skills-state.json";
const STATE_VERSION: u32 = 1;
pub const MAX_LEVEL: u32 = 100;
pub const MAX_GRANT_XP: u64 = 10_000;
pub const MAX_TOTAL_XP: u64 = 1_000_000_000_000;
pub const SKILLS_PREFIX: &str = "[Skills]";
pub const MAX_PARTY_SIZE: usize = 8;

mod placeholders;

mod storage;
use crate::storage::{atomic_write, confined_read_path, confined_write_path};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SkillsConfig {
    pub xp_multiplier_percent: u64,
    pub perk_bonus_enabled: bool,
    pub abilities_enabled: bool,
    pub party_share_percent: u64,
}

impl Default for SkillsConfig {
    fn default() -> Self {
        Self {
            xp_multiplier_percent: 100,
            perk_bonus_enabled: true,
            abilities_enabled: true,
            party_share_percent: 25,
        }
    }
}

impl SkillsConfig {
    #[must_use]
    pub fn normalized(mut self) -> Self {
        self.xp_multiplier_percent = self.xp_multiplier_percent.clamp(1, 1_000);
        self.party_share_percent = self.party_share_percent.min(100);
        self
    }
}

pub fn load_config(store: &dyn ConfigStore) -> SdkResult<SkillsConfig> {
    match store.load_raw(CONFIG_PATH)? {
        Some(raw) => toml::from_str::<SkillsConfig>(&raw)
            .map(SkillsConfig::normalized)
            .map_err(|err| {
                sunrise_plugin_sdk::error::SdkError::ConfigError(format!(
                    "invalid {CONFIG_PATH}: {err}"
                ))
            }),
        None => Ok(SkillsConfig::default().normalized()),
    }
}

pub fn save_config(store: &dyn ConfigStore, config: &SkillsConfig) -> SdkResult<()> {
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
pub enum Skill {
    Mining,
    Woodcutting,
    Combat,
    Archery,
    Herbalism,
    Fishing,
}

impl Skill {
    pub const ALL: [Skill; 6] = [
        Skill::Mining,
        Skill::Woodcutting,
        Skill::Combat,
        Skill::Archery,
        Skill::Herbalism,
        Skill::Fishing,
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Mining => "Mining",
            Self::Woodcutting => "Woodcutting",
            Self::Combat => "Combat",
            Self::Archery => "Archery",
            Self::Herbalism => "Herbalism",
            Self::Fishing => "Fishing",
        }
    }
}

impl FromStr for Skill {
    type Err = SkillError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.to_ascii_lowercase().as_str() {
            "mining" => Ok(Self::Mining),
            "woodcutting" | "woodcut" => Ok(Self::Woodcutting),
            "combat" => Ok(Self::Combat),
            "archery" => Ok(Self::Archery),
            "herbalism" => Ok(Self::Herbalism),
            "fishing" => Ok(Self::Fishing),
            _ => Err(SkillError::UnknownSkill),
        }
    }
}

impl fmt::Display for Skill {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkillError {
    UnknownSkill,
    ZeroXp,
    XpTooLarge,
    InvalidAmount,
    UnknownAbility,
    AbilityLocked,
    AbilityOnCooldown(u64),
    AbilitiesDisabled,
    AlreadyInParty,
    NotInParty,
    PartyFull,
}

impl fmt::Display for SkillError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownSkill => f.write_str("unknown skill"),
            Self::ZeroXp => f.write_str("xp grant must be greater than zero"),
            Self::XpTooLarge => write!(f, "xp grant exceeds {MAX_GRANT_XP} per call"),
            Self::InvalidAmount => f.write_str("xp amount must be a positive integer"),
            Self::UnknownAbility => f.write_str("unknown ability"),
            Self::AbilityLocked => f.write_str("ability is locked at your current skill level"),
            Self::AbilityOnCooldown(remaining) => {
                write!(f, "ability is on cooldown for {} ms", remaining)
            }
            Self::AbilitiesDisabled => f.write_str("active abilities are disabled"),
            Self::AlreadyInParty => f.write_str("player is already in a party"),
            Self::NotInParty => f.write_str("player is not in a party"),
            Self::PartyFull => f.write_str("party is full"),
        }
    }
}

impl std::error::Error for SkillError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActiveAbility {
    SuperBreaker,
    TreeFeller,
    GigaDrill,
    Berserk,
}

impl ActiveAbility {
    pub const ALL: [ActiveAbility; 4] = [
        Self::SuperBreaker,
        Self::TreeFeller,
        Self::GigaDrill,
        Self::Berserk,
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::SuperBreaker => "Super Breaker",
            Self::TreeFeller => "Tree Feller",
            Self::GigaDrill => "Giga Drill",
            Self::Berserk => "Berserk",
        }
    }

    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::SuperBreaker => "super_breaker",
            Self::TreeFeller => "tree_feller",
            Self::GigaDrill => "giga_drill",
            Self::Berserk => "berserk",
        }
    }

    #[must_use]
    pub const fn skill(self) -> Skill {
        match self {
            Self::SuperBreaker | Self::GigaDrill => Skill::Mining,
            Self::TreeFeller => Skill::Woodcutting,
            Self::Berserk => Skill::Combat,
        }
    }

    #[must_use]
    pub const fn required_level(self) -> u32 {
        match self {
            Self::SuperBreaker => 10,
            Self::TreeFeller => 10,
            Self::GigaDrill => 20,
            Self::Berserk => 15,
        }
    }

    #[must_use]
    pub const fn cooldown_ms(self) -> u64 {
        match self {
            Self::SuperBreaker => 60_000,
            Self::TreeFeller => 90_000,
            Self::GigaDrill => 120_000,
            Self::Berserk => 120_000,
        }
    }

    #[must_use]
    pub const fn duration_ms(self) -> u64 {
        match self {
            Self::SuperBreaker => 10_000,
            Self::TreeFeller => 15_000,
            Self::GigaDrill => 15_000,
            Self::Berserk => 10_000,
        }
    }

    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::SuperBreaker => "Double Mining XP while active",
            Self::TreeFeller => "Fell connected logs while active",
            Self::GigaDrill => "Break a 3x3 mining area while active",
            Self::Berserk => "Deal 50% more melee damage while active",
        }
    }
}

impl FromStr for ActiveAbility {
    type Err = SkillError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "super_breaker" | "superbreaker" | "breaker" => Ok(Self::SuperBreaker),
            "tree_feller" | "treefeller" | "feller" => Ok(Self::TreeFeller),
            "giga_drill" | "gigadrill" | "drill" => Ok(Self::GigaDrill),
            "berserk" => Ok(Self::Berserk),
            _ => Err(SkillError::UnknownAbility),
        }
    }
}

impl fmt::Display for ActiveAbility {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AbilityActivation {
    pub ability: ActiveAbility,
    pub expires_at_ms: u64,
    pub cooldown_until_ms: u64,
}

#[must_use]
pub fn system_clock_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// XP required to advance from `level` to `level + 1`.
#[must_use]
pub const fn xp_to_next_level(level: u32) -> u64 {
    if level >= MAX_LEVEL {
        return 0;
    }
    100 + (level as u64 - 1) * 75
}

/// Total XP required to reach `level` from level 1.
#[must_use]
pub fn xp_for_level(level: u32) -> u64 {
    let capped = level.clamp(1, MAX_LEVEL);
    (1..capped).map(xp_to_next_level).sum()
}

/// Converts total XP into a level and the XP progress within that level.
#[must_use]
pub fn level_from_xp(total_xp: u64) -> (u32, u64) {
    let mut level = 1;
    let mut remaining = total_xp;
    while level < MAX_LEVEL {
        let needed = xp_to_next_level(level);
        if remaining < needed {
            break;
        }
        remaining -= needed;
        level += 1;
    }
    if level >= MAX_LEVEL {
        (MAX_LEVEL, 0)
    } else {
        (level, remaining)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ActivePerk {
    pub skill: Skill,
    pub level_required: u32,
    pub name: String,
    pub description: String,
}

/// Active perks unlocked by `skill` at its current `level`.
#[must_use]
pub fn active_perks(skill: Skill, level: u32) -> Vec<ActivePerk> {
    let table: [(u32, &str, &str); 3] = match skill {
        Skill::Mining => [
            (10, "Double Ore", "Chance for an extra ore drop"),
            (50, "Vein Sense", "Nearby ores are highlighted on break"),
            (90, "Motherlode", "Rare chance to triple ore drops"),
        ],
        Skill::Woodcutting => [
            (10, "Tree Feller", "Chance to fell an extra log"),
            (50, "Timber Chain", "Breaks a short run of connected logs"),
            (90, "Ancient Growth", "Rare chance to triple log drops"),
        ],
        Skill::Combat => [
            (10, "Sharp Edge", "Bonus melee damage"),
            (50, "Counterstrike", "Reflect a fraction of taken damage"),
            (90, "Executioner", "Bonus damage against low-health foes"),
        ],
        Skill::Archery => [
            (10, "Steady Aim", "Reduced arrow spread"),
            (50, "Power Draw", "Bonus arrow damage"),
            (90, "Piercing Shot", "Arrows pierce a second target"),
        ],
        Skill::Herbalism => [
            (10, "Green Thumb", "Chance for an extra harvest"),
            (50, "Double Harvest", "Harvested crops drop twice"),
            (90, "Nature's Bounty", "Rare chance for bonus seeds"),
        ],
        Skill::Fishing => [
            (10, "Lucky Hook", "Chance for an extra fish"),
            (50, "Treasure Hunter", "Chance to reel up treasure"),
            (90, "Master Angler", "Rare chance for double treasure"),
        ],
    };
    table
        .iter()
        .filter(|(required, _, _)| level >= *required)
        .map(|(required, name, description)| ActivePerk {
            skill,
            level_required: *required,
            name: (*name).to_owned(),
            description: (*description).to_owned(),
        })
        .collect()
}

/// Passive percentage bonus for a skill at `level`.
#[must_use]
pub const fn passive_bonus_percent(skill: Skill, level: u32) -> u32 {
    let capped = if level > MAX_LEVEL { MAX_LEVEL } else { level };
    let base = capped.saturating_sub(1);
    match skill {
        Skill::Mining => base / 2,
        Skill::Woodcutting => base / 2,
        Skill::Combat => base,
        Skill::Archery => base.saturating_mul(3) / 4,
        Skill::Herbalism => base / 2,
        Skill::Fishing => base.saturating_mul(2) / 3,
    }
}

/// Maps a broken block material key to the skill that gains XP from it.
#[must_use]
pub fn skill_for_block(material_key: &str) -> Option<Skill> {
    let key = material_key.to_ascii_lowercase();
    if key.ends_with("_log") || key.ends_with("_wood") || key.ends_with("_stem") {
        return Some(Skill::Woodcutting);
    }
    if key.contains("ore")
        || matches!(
            key.as_str(),
            "stone"
                | "deepslate"
                | "cobblestone"
                | "andesite"
                | "granite"
                | "diorite"
                | "netherrack"
                | "ancient_debris"
                | "basalt"
                | "tuff"
                | "calcite"
        )
    {
        return Some(Skill::Mining);
    }
    if matches!(
        key.as_str(),
        "wheat"
            | "carrots"
            | "potatoes"
            | "beetroots"
            | "melon"
            | "pumpkin"
            | "sugar_cane"
            | "sweet_berry_bush"
            | "pumpkin_stem"
            | "melon_stem"
    ) {
        return Some(Skill::Herbalism);
    }
    None
}

/// Maps a crafted result material key to the skill that gains XP from crafting it.
#[must_use]
pub fn skill_for_crafted(material_key: &str) -> Option<Skill> {
    let key = material_key.to_ascii_lowercase();
    if key.ends_with("_planks") || key == "stick" || key == "crafting_table" {
        return Some(Skill::Woodcutting);
    }
    if key == "bread" || key == "cookie" || key == "cake" || key == "golden_apple" {
        return Some(Skill::Herbalism);
    }
    None
}

fn base_xp_for_block(material_key: &str) -> u64 {
    let key = material_key.to_ascii_lowercase();
    if key.contains("ore") || key == "ancient_debris" {
        12
    } else if key.ends_with("_log") || key.ends_with("_wood") {
        8
    } else if key.starts_with("wheat") || key == "carrots" || key == "potatoes" {
        4
    } else {
        6
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SkillProgress {
    pub player: PlayerId,
    pub skill: Skill,
    pub level: u32,
    pub xp: u64,
    pub xp_within_level: u64,
    pub xp_to_next: u64,
    pub leveled_up: bool,
    pub levels_gained: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PlayerSkills {
    pub player: PlayerId,
    pub total_level: u32,
    pub total_xp: u64,
    pub skills: BTreeMap<Skill, SkillEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SkillEntry {
    pub level: u32,
    pub xp: u64,
    pub xp_to_next: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SkillPanelSnapshot {
    pub plugin: String,
    pub players: usize,
    pub total_xp: u64,
    pub total_grants: u64,
    pub level_ups: u64,
    pub highest_level: u32,
    pub per_skill_xp: BTreeMap<Skill, u64>,
    pub perks_active: usize,
    pub abilities_activated: u64,
    pub party_xp_shared: u64,
    pub parties: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    players: BTreeMap<PlayerId, BTreeMap<Skill, u64>>,
    #[serde(default)]
    total_grants: u64,
    #[serde(default)]
    level_ups: u64,
    #[serde(default)]
    last_used: BTreeMap<PlayerId, BTreeMap<ActiveAbility, u64>>,
    #[serde(default)]
    active_until: BTreeMap<PlayerId, BTreeMap<ActiveAbility, u64>>,
    #[serde(default)]
    parties: BTreeMap<PlayerId, BTreeSet<PlayerId>>,
    #[serde(default)]
    abilities_activated: u64,
    #[serde(default)]
    party_xp_shared: u64,
}

struct SkillsState {
    players: BTreeMap<PlayerId, BTreeMap<Skill, u64>>,
    total_grants: u64,
    level_ups: u64,
    xp_multiplier_percent: u64,
    perk_bonus_enabled: bool,
    abilities_enabled: bool,
    party_share_percent: u64,
    last_used: BTreeMap<PlayerId, BTreeMap<ActiveAbility, u64>>,
    active_until: BTreeMap<PlayerId, BTreeMap<ActiveAbility, u64>>,
    parties: BTreeMap<PlayerId, BTreeSet<PlayerId>>,
    abilities_activated: u64,
    party_xp_shared: u64,
    revision: u64,
}

pub struct SkillsService {
    state: Mutex<SkillsState>,
    data_dir: Mutex<Option<PathBuf>>,
    write_lock: Arc<Mutex<()>>,
    last_written_revision: Arc<Mutex<u64>>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl SkillsService {
    #[must_use]
    pub fn new() -> Self {
        Self::with_clock(Arc::new(system_clock_millis))
    }

    #[must_use]
    pub fn with_clock(clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        let config = SkillsConfig::default();
        Self {
            state: Mutex::new(SkillsState {
                players: BTreeMap::new(),
                total_grants: 0,
                level_ups: 0,
                xp_multiplier_percent: config.xp_multiplier_percent,
                perk_bonus_enabled: config.perk_bonus_enabled,
                abilities_enabled: config.abilities_enabled,
                party_share_percent: config.party_share_percent,
                last_used: BTreeMap::new(),
                active_until: BTreeMap::new(),
                parties: BTreeMap::new(),
                abilities_activated: 0,
                party_xp_shared: 0,
                revision: 0,
            }),
            data_dir: Mutex::new(None),
            write_lock: Arc::new(Mutex::new(())),
            last_written_revision: Arc::new(Mutex::new(0)),
            clock,
        }
    }

    fn now(&self) -> u64 {
        (self.clock)()
    }

    #[must_use]
    pub fn current_time_ms(&self) -> u64 {
        self.now()
    }

    pub fn set_data_dir(&self, dir: PathBuf) {
        *self.data_dir.lock().unwrap_or_else(PoisonError::into_inner) = Some(dir);
    }

    fn lock(&self) -> MutexGuard<'_, SkillsState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[must_use]
    pub fn config(&self) -> SkillsConfig {
        let state = self.lock();
        SkillsConfig {
            xp_multiplier_percent: state.xp_multiplier_percent,
            perk_bonus_enabled: state.perk_bonus_enabled,
            abilities_enabled: state.abilities_enabled,
            party_share_percent: state.party_share_percent,
        }
        .normalized()
    }

    pub fn replace_config(&self, config: SkillsConfig) {
        let config = config.normalized();
        let mut state = self.lock();
        state.xp_multiplier_percent = config.xp_multiplier_percent;
        state.perk_bonus_enabled = config.perk_bonus_enabled;
        state.abilities_enabled = config.abilities_enabled;
        state.party_share_percent = config.party_share_percent;
        state.revision = state.revision.saturating_add(1);
    }

    pub fn reload_config(&self, store: &dyn ConfigStore) -> SdkResult<SkillsConfig> {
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
        Some((
            dir,
            state.revision,
            StoredState {
                version: STATE_VERSION,
                players: state.players.clone(),
                total_grants: state.total_grants,
                level_ups: state.level_ups,
                last_used: state.last_used.clone(),
                active_until: state.active_until.clone(),
                parties: state.parties.clone(),
                abilities_activated: state.abilities_activated,
                party_xp_shared: state.party_xp_shared,
            },
        ))
    }

    /// Restores per-player skill XP and counters after a crash or restart.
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
        let mut players = BTreeMap::new();
        for (player, skills) in stored.players {
            let capped: BTreeMap<Skill, u64> = skills
                .into_iter()
                .map(|(skill, xp)| (skill, xp.min(MAX_TOTAL_XP)))
                .collect();
            if !capped.is_empty() {
                players.insert(player, capped);
            }
        }
        let mut state = self.lock();
        let parties: BTreeMap<PlayerId, BTreeSet<PlayerId>> = stored
            .parties
            .into_iter()
            .filter(|(leader, members)| !members.is_empty() && members.contains(leader))
            .collect();
        state.players = players;
        state.total_grants = stored.total_grants;
        state.level_ups = stored.level_ups;
        state.last_used = stored.last_used;
        state.active_until = stored.active_until;
        state.parties = parties;
        state.abilities_activated = stored.abilities_activated;
        state.party_xp_shared = stored.party_xp_shared;
        state.revision = state.revision.saturating_add(1);
        Ok(true)
    }

    /// Atomically persists skill state without holding the state mutex.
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

    pub fn grant_xp(
        &self,
        player: PlayerId,
        skill: Skill,
        amount: u64,
    ) -> Result<SkillProgress, SkillError> {
        if amount == 0 {
            return Err(SkillError::ZeroXp);
        }
        if amount > MAX_GRANT_XP {
            return Err(SkillError::XpTooLarge);
        }
        let progress = {
            let mut state = self.lock();
            let total_xp = {
                let skills = state.players.entry(player).or_default();
                let total = skills.entry(skill).or_insert(0);
                *total = total.saturating_add(amount).min(MAX_TOTAL_XP);
                *total
            };
            let (old_level, _) = level_from_xp(total_xp.saturating_sub(amount));
            let (new_level, progress) = level_from_xp(total_xp);
            let levels_gained = new_level.saturating_sub(old_level);
            state.total_grants = state.total_grants.saturating_add(1);
            state.level_ups = state.level_ups.saturating_add(u64::from(levels_gained));
            state.revision = state.revision.saturating_add(1);
            SkillProgress {
                player,
                skill,
                level: new_level,
                xp: total_xp,
                xp_within_level: progress,
                xp_to_next: xp_to_next_level(new_level),
                leveled_up: levels_gained > 0,
                levels_gained,
            }
        };
        self.persist_state_async();
        Ok(progress)
    }

    /// Sets a player's exact skill XP (admin override), returning the resulting progress.
    pub fn set_xp(
        &self,
        player: PlayerId,
        skill: Skill,
        total_xp: u64,
    ) -> Result<SkillProgress, SkillError> {
        let capped = total_xp.min(MAX_TOTAL_XP);
        let progress = {
            let mut state = self.lock();
            let previous = state
                .players
                .get(&player)
                .and_then(|skills| skills.get(&skill))
                .copied()
                .unwrap_or(0);
            let old_level = level_from_xp(previous).0;
            state
                .players
                .entry(player)
                .or_default()
                .insert(skill, capped);
            let (new_level, progress) = level_from_xp(capped);
            let levels_gained = new_level.saturating_sub(old_level);
            state.level_ups = state.level_ups.saturating_add(u64::from(levels_gained));
            state.revision = state.revision.saturating_add(1);
            SkillProgress {
                player,
                skill,
                level: new_level,
                xp: capped,
                xp_within_level: progress,
                xp_to_next: xp_to_next_level(new_level),
                leveled_up: levels_gained > 0,
                levels_gained,
            }
        };
        self.persist_state_async();
        Ok(progress)
    }

    /// Removes all skill XP for `player`, returning whether any data was removed.
    pub fn reset_player(&self, player: PlayerId) -> bool {
        let removed = {
            let mut state = self.lock();
            let removed = state.players.remove(&player).is_some();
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

    /// Percentage XP bonus from passive perks for `player`'s current level in `skill`.
    #[must_use]
    pub fn perk_bonus_percent(&self, player: PlayerId, skill: Skill) -> u32 {
        let state = self.lock();
        if !state.perk_bonus_enabled {
            return 0;
        }
        let xp = state
            .players
            .get(&player)
            .and_then(|skills| skills.get(&skill))
            .copied()
            .unwrap_or(0);
        let (level, _) = level_from_xp(xp);
        passive_bonus_percent(skill, level)
    }

    /// Applies config multiplier and passive perk bonus, then grants the resulting XP.
    pub fn hook_xp(&self, player: PlayerId, skill: Skill, base_xp: u64) -> Option<SkillProgress> {
        let now = self.now();
        self.hook_xp_scaled(player, skill, base_xp, 100, now)
    }

    /// Applies an extra ability multiplier (percent) on top of config and passive bonuses.
    pub fn hook_xp_scaled(
        &self,
        player: PlayerId,
        skill: Skill,
        base_xp: u64,
        extra_percent: u64,
        _now_ms: u64,
    ) -> Option<SkillProgress> {
        if base_xp == 0 {
            return None;
        }
        let (multiplier, bonus) = {
            let state = self.lock();
            let multiplier = state.xp_multiplier_percent.max(1);
            let bonus = if state.perk_bonus_enabled {
                let xp = state
                    .players
                    .get(&player)
                    .and_then(|skills| skills.get(&skill))
                    .copied()
                    .unwrap_or(0);
                let (level, _) = level_from_xp(xp);
                u64::from(passive_bonus_percent(skill, level))
            } else {
                0
            };
            (multiplier, bonus)
        };
        let numerator = base_xp
            .saturating_mul(multiplier)
            .saturating_mul(extra_percent.max(1))
            .saturating_mul(100 + bonus);
        let scaled = numerator.saturating_add(999_999) / 1_000_000;
        let amount = scaled.clamp(1, MAX_GRANT_XP);
        self.grant_xp(player, skill, amount).ok()
    }

    pub fn activate_ability(
        &self,
        player: PlayerId,
        ability: ActiveAbility,
        now_ms: u64,
    ) -> Result<AbilityActivation, SkillError> {
        let activation = {
            let mut state = self.lock();
            if !state.abilities_enabled {
                return Err(SkillError::AbilitiesDisabled);
            }
            let xp = state
                .players
                .get(&player)
                .and_then(|skills| skills.get(&ability.skill()))
                .copied()
                .unwrap_or(0);
            let (level, _) = level_from_xp(xp);
            if level < ability.required_level() {
                return Err(SkillError::AbilityLocked);
            }
            if let Some(last) = state
                .last_used
                .get(&player)
                .and_then(|map| map.get(&ability))
                .copied()
            {
                let cooldown_until = last.saturating_add(ability.cooldown_ms());
                if now_ms < cooldown_until {
                    return Err(SkillError::AbilityOnCooldown(
                        cooldown_until.saturating_sub(now_ms),
                    ));
                }
            }
            let cooldown_until = now_ms.saturating_add(ability.cooldown_ms());
            let expires_at = now_ms.saturating_add(ability.duration_ms());
            state
                .last_used
                .entry(player)
                .or_default()
                .insert(ability, now_ms);
            state
                .active_until
                .entry(player)
                .or_default()
                .insert(ability, expires_at);
            state.abilities_activated = state.abilities_activated.saturating_add(1);
            state.revision = state.revision.saturating_add(1);
            AbilityActivation {
                ability,
                expires_at_ms: expires_at,
                cooldown_until_ms: cooldown_until,
            }
        };
        self.persist_state_async();
        Ok(activation)
    }

    pub fn activate_ability_now(
        &self,
        player: PlayerId,
        ability: ActiveAbility,
    ) -> Result<AbilityActivation, SkillError> {
        let now = self.now();
        self.activate_ability(player, ability, now)
    }

    #[must_use]
    pub fn is_ability_active(&self, player: PlayerId, ability: ActiveAbility, now_ms: u64) -> bool {
        let state = self.lock();
        state.abilities_enabled
            && state
                .active_until
                .get(&player)
                .and_then(|map| map.get(&ability))
                .is_some_and(|until| now_ms < *until)
    }

    #[must_use]
    pub fn ability_cooldown_remaining(
        &self,
        player: PlayerId,
        ability: ActiveAbility,
        now_ms: u64,
    ) -> u64 {
        let state = self.lock();
        let last = state
            .last_used
            .get(&player)
            .and_then(|map| map.get(&ability))
            .copied()
            .unwrap_or(0);
        last.saturating_add(ability.cooldown_ms())
            .saturating_sub(now_ms)
    }

    #[must_use]
    pub fn active_abilities(&self, player: PlayerId, now_ms: u64) -> Vec<ActiveAbility> {
        let state = self.lock();
        if !state.abilities_enabled {
            return Vec::new();
        }
        ActiveAbility::ALL
            .into_iter()
            .filter(|ability| {
                state
                    .active_until
                    .get(&player)
                    .and_then(|map| map.get(ability))
                    .is_some_and(|until| now_ms < *until)
            })
            .collect()
    }

    /// Shares a percentage of the XP event with online party members.
    pub fn share_party_xp(
        &self,
        player: PlayerId,
        skill: Skill,
        base_xp: u64,
        online: &[PlayerId],
        now_ms: u64,
    ) -> Vec<(PlayerId, SkillProgress)> {
        let _ = now_ms;
        if base_xp == 0 {
            return Vec::new();
        }
        let recipients: Vec<PlayerId> = {
            let state = self.lock();
            let percent = state.party_share_percent;
            if percent == 0 {
                return Vec::new();
            }
            let Some(leader) = Self::party_of_locked(&state, player) else {
                return Vec::new();
            };
            let Some(members) = state.parties.get(&leader) else {
                return Vec::new();
            };
            members
                .iter()
                .copied()
                .filter(|member| *member != player && online.contains(member))
                .collect()
        };
        let percent = self.lock().party_share_percent;
        if percent == 0 {
            return Vec::new();
        }
        let share = (base_xp.saturating_mul(percent) / 100).max(1);
        let mut granted = Vec::new();
        for member in recipients {
            if let Ok(progress) = self.grant_xp(member, skill, share.min(MAX_GRANT_XP)) {
                granted.push((member, progress));
            }
        }
        if !granted.is_empty() {
            let mut state = self.lock();
            state.party_xp_shared = state
                .party_xp_shared
                .saturating_add(u64::try_from(granted.len()).unwrap_or(u64::MAX));
            state.revision = state.revision.saturating_add(1);
            drop(state);
            self.persist_state_async();
        }
        granted
    }

    fn party_of_locked(state: &SkillsState, player: PlayerId) -> Option<PlayerId> {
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

    pub fn create_party(&self, leader: PlayerId) -> Result<(), SkillError> {
        {
            let mut state = self.lock();
            if Self::party_of_locked(&state, leader).is_some() {
                return Err(SkillError::AlreadyInParty);
            }
            let mut members = BTreeSet::new();
            members.insert(leader);
            state.parties.insert(leader, members);
            state.revision = state.revision.saturating_add(1);
        }
        self.persist_state_async();
        Ok(())
    }

    pub fn join_party(&self, leader: PlayerId, member: PlayerId) -> Result<(), SkillError> {
        {
            let mut state = self.lock();
            if member == leader {
                return Err(SkillError::AlreadyInParty);
            }
            if Self::party_of_locked(&state, member).is_some() {
                return Err(SkillError::AlreadyInParty);
            }
            let Some(members) = state.parties.get_mut(&leader) else {
                return Err(SkillError::NotInParty);
            };
            if members.len() >= MAX_PARTY_SIZE {
                return Err(SkillError::PartyFull);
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
    pub fn skill_xp(&self, player: PlayerId, skill: Skill) -> u64 {
        self.lock()
            .players
            .get(&player)
            .and_then(|skills| skills.get(&skill))
            .copied()
            .unwrap_or(0)
    }

    #[must_use]
    pub fn player_skills(&self, player: PlayerId) -> PlayerSkills {
        let state = self.lock();
        let empty = BTreeMap::new();
        let skills = state.players.get(&player).unwrap_or(&empty);
        let mut entries = BTreeMap::new();
        let mut total_level = 0;
        let mut total_xp = 0;
        for skill in Skill::ALL {
            let xp = skills.get(&skill).copied().unwrap_or(0);
            let (level, _) = level_from_xp(xp);
            total_level += level;
            total_xp += xp;
            entries.insert(
                skill,
                SkillEntry {
                    level,
                    xp,
                    xp_to_next: xp_to_next_level(level),
                },
            );
        }
        PlayerSkills {
            player,
            total_level,
            total_xp,
            skills: entries,
        }
    }

    #[must_use]
    pub fn leaderboard(&self, skill: Option<Skill>, limit: usize) -> Vec<(PlayerId, u64, u32)> {
        let state = self.lock();
        let mut rows: Vec<(PlayerId, u64, u32)> = state
            .players
            .iter()
            .map(|(player, skills)| {
                let xp = match skill {
                    Some(skill) => skills.get(&skill).copied().unwrap_or(0),
                    None => skills.values().copied().sum(),
                };
                let (level, _) = level_from_xp(xp);
                (*player, xp, level)
            })
            .filter(|(_, xp, _)| *xp > 0)
            .collect();
        rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        rows.truncate(limit);
        rows
    }

    #[must_use]
    pub fn panel_snapshot(&self) -> SkillPanelSnapshot {
        let state = self.lock();
        let mut per_skill_xp: BTreeMap<Skill, u64> =
            Skill::ALL.iter().map(|skill| (*skill, 0)).collect();
        let mut total_xp = 0u64;
        let mut highest_level = 0u32;
        let mut perks_active = 0usize;
        for skills in state.players.values() {
            for (skill, xp) in skills {
                *per_skill_xp.entry(*skill).or_insert(0) += *xp;
                total_xp = total_xp.saturating_add(*xp);
                let (level, _) = level_from_xp(*xp);
                highest_level = highest_level.max(level);
                if state.perk_bonus_enabled {
                    perks_active += active_perks(*skill, level).len();
                }
            }
        }
        SkillPanelSnapshot {
            plugin: PLUGIN_NAME.to_owned(),
            players: state.players.len(),
            total_xp,
            total_grants: state.total_grants,
            level_ups: state.level_ups,
            highest_level,
            per_skill_xp,
            perks_active,
            abilities_activated: state.abilities_activated,
            party_xp_shared: state.party_xp_shared,
            parties: state.parties.len(),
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
        let lines: Vec<String> = snapshot
            .per_skill_xp
            .iter()
            .map(|(skill, xp)| format!("{}: {} xp", skill.name(), xp))
            .collect();
        PanelDescriptor::new(PLUGIN_NAME, Component::text("Sunrise Skills"))
            .with_revision(state.revision)
            .with_widgets(vec![
                PanelWidget::metric("players", snapshot.players as f64),
                PanelWidget::metric("total_xp", snapshot.total_xp as f64),
                PanelWidget::metric("level_ups", snapshot.level_ups as f64),
                PanelWidget::metric("highest_level", f64::from(snapshot.highest_level)),
                PanelWidget::metric("perks_active", snapshot.perks_active as f64),
                PanelWidget::log(lines),
            ])
    }
}

impl Default for SkillsService {
    fn default() -> Self {
        Self::new()
    }
}

pub fn plugin_meta() -> PluginMeta {
    PluginMeta::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION")).with_api_version(ApiVersion::new(8, 0))
}

pub struct SunriseSkillsPlugin {
    meta: PluginMeta,
    service: Arc<SkillsService>,
}

impl SunriseSkillsPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self::with_service(Arc::new(SkillsService::new()))
    }

    #[must_use]
    pub fn with_service(service: Arc<SkillsService>) -> Self {
        Self {
            meta: plugin_meta(),
            service,
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<SkillsService> {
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

impl Default for SunriseSkillsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

fn handle_skills_command(
    service: &SkillsService,
    ctx: &CommandContext<'_>,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(player) = ctx.actor.player_id() else {
        let message = format!("{SKILLS_PREFIX} Player-only command.");
        sink.send_message(&message);
        return CommandResult::Error(message);
    };
    let now = service.current_time_ms();
    match ctx.args.first().map(String::as_str) {
        None => {
            let progress = service.player_skills(player);
            let summary: Vec<String> = progress
                .skills
                .iter()
                .map(|(skill, entry)| {
                    format!("{} lvl {} ({} xp)", skill.name(), entry.level, entry.xp)
                })
                .collect();
            let message = format!(
                "{SKILLS_PREFIX} Total level {} | {}",
                progress.total_level,
                summary.join(", ")
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some("abilities") => {
            let progress = service.player_skills(player);
            let lines: Vec<String> = ActiveAbility::ALL
                .iter()
                .map(|ability| {
                    let level = progress.skills[&ability.skill()].level;
                    let state = if service.is_ability_active(player, *ability, now) {
                        "active".to_owned()
                    } else {
                        let remaining = service.ability_cooldown_remaining(player, *ability, now);
                        if remaining > 0 {
                            format!("cooldown {}ms", remaining)
                        } else if level < ability.required_level() {
                            format!("locked lvl {}", ability.required_level())
                        } else {
                            "ready".to_owned()
                        }
                    };
                    format!("{} ({})", ability.name(), state)
                })
                .collect();
            let message = format!("{SKILLS_PREFIX} Abilities: {}", lines.join(", "));
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some("ability") | Some("use") => {
            let Some(raw) = ctx.args.get(1) else {
                return CommandResult::Usage("/skills ability <name>".to_owned());
            };
            let ability = match raw.parse::<ActiveAbility>() {
                Ok(ability) => ability,
                Err(err) => {
                    let message = format!("{SKILLS_PREFIX} {err}");
                    sink.send_message(&message);
                    return CommandResult::Error(message);
                }
            };
            match service.activate_ability(player, ability, now) {
                Ok(activation) => {
                    let message = format!(
                        "{SKILLS_PREFIX} Activated {} until {} (cooldown ready at {}).",
                        activation.ability, activation.expires_at_ms, activation.cooldown_until_ms
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{SKILLS_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        Some(other) => {
            let message = format!("{SKILLS_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&message);
            CommandResult::Usage(message)
        }
    }
}

fn handle_mctop_command(
    service: &SkillsService,
    ctx: &CommandContext<'_>,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let skill = match ctx.args.first() {
        Some(raw) => match raw.parse::<Skill>() {
            Ok(skill) => Some(skill),
            Err(err) => {
                let message = format!("{SKILLS_PREFIX} {err}");
                sink.send_message(&message);
                return CommandResult::Error(message);
            }
        },
        None => None,
    };
    let rows = service.leaderboard(skill, 5);
    let body = if rows.is_empty() {
        "no ranked players".to_owned()
    } else {
        rows.iter()
            .enumerate()
            .map(|(index, (player, xp, level))| {
                format!("#{} {} lvl {} ({} xp)", index + 1, player, level, xp)
            })
            .collect::<Vec<_>>()
            .join(" | ")
    };
    let scope = skill.map_or_else(|| "overall".to_owned(), |skill| skill.name().to_owned());
    let message = format!("{SKILLS_PREFIX} Top ({scope}): {body}");
    sink.send_message(&message);
    CommandResult::Ok(Some(message))
}

fn resolve_player(
    server: &dyn sunrise_plugin_sdk::prelude::ServerContext,
    raw: &str,
) -> Option<PlayerId> {
    server
        .player_by_name(raw)
        .or_else(|| server.offline_player_by_name(raw).map(|player| player.id()))
}

fn handle_skills_admin_command(
    service: &SkillsService,
    ctx: &CommandContext<'_>,
    server: &mut dyn sunrise_plugin_sdk::prelude::ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(sub) = ctx.args.first().map(String::as_str) else {
        let usage = format!("{SKILLS_PREFIX} Usage: /skillsadmin <reload|grant|set|reset|status>");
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
                        "{SKILLS_PREFIX} Config reloaded: xp_multiplier={}% perks={}",
                        config.xp_multiplier_percent, config.perk_bonus_enabled
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{SKILLS_PREFIX} Reload failed: {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "grant" | "set" => {
            let (Some(raw_player), Some(raw_skill), Some(raw_amount)) =
                (ctx.args.get(1), ctx.args.get(2), ctx.args.get(3))
            else {
                return CommandResult::Usage(format!(
                    "/skillsadmin {sub} <player> <skill> <amount>"
                ));
            };
            let Some(player) = resolve_player(server, raw_player) else {
                let message = format!("{SKILLS_PREFIX} Unknown player '{raw_player}'.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let skill = match raw_skill.parse::<Skill>() {
                Ok(skill) => skill,
                Err(err) => {
                    let message = format!("{SKILLS_PREFIX} {err}");
                    sink.send_message(&message);
                    return CommandResult::Error(message);
                }
            };
            let Ok(amount) = raw_amount.parse::<u64>() else {
                let message = format!("{SKILLS_PREFIX} {}", SkillError::InvalidAmount);
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let result = if sub == "grant" {
                service.grant_xp(player, skill, amount).map(|progress| {
                    format!(
                        "{SKILLS_PREFIX} Granted {} xp to {} (now lvl {}, {} xp).",
                        amount,
                        skill.name(),
                        progress.level,
                        progress.xp
                    )
                })
            } else {
                service.set_xp(player, skill, amount).map(|progress| {
                    format!(
                        "{SKILLS_PREFIX} Set {} to {} xp for player (lvl {}).",
                        skill.name(),
                        progress.xp,
                        progress.level
                    )
                })
            };
            match result {
                Ok(message) => {
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{SKILLS_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "reset" => {
            let Some(raw_player) = ctx.args.get(1) else {
                return CommandResult::Usage("/skillsadmin reset <player>".to_owned());
            };
            let Some(player) = resolve_player(server, raw_player) else {
                let message = format!("{SKILLS_PREFIX} Unknown player '{raw_player}'.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let removed = service.reset_player(player);
            let message = if removed {
                format!("{SKILLS_PREFIX} Reset all skills for {raw_player}.")
            } else {
                format!("{SKILLS_PREFIX} {raw_player} had no skill data.")
            };
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "status" => {
            let snapshot = service.panel_snapshot();
            let message = format!(
                "{SKILLS_PREFIX} players={} total_xp={} grants={} level_ups={} highest_level={}",
                snapshot.players,
                snapshot.total_xp,
                snapshot.total_grants,
                snapshot.level_ups,
                snapshot.highest_level
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        other => {
            let usage = format!("{SKILLS_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&usage);
            CommandResult::Usage(usage)
        }
    }
}

fn handle_party_command(
    service: &SkillsService,
    ctx: &CommandContext<'_>,
    server: &mut dyn sunrise_plugin_sdk::prelude::ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(player) = ctx.actor.player_id() else {
        let message = format!("{SKILLS_PREFIX} Player-only command.");
        sink.send_message(&message);
        return CommandResult::Error(message);
    };
    let result = match ctx.args.first().map(String::as_str) {
        None | Some("info") => {
            let members = service.party_members(player);
            let message = if members.is_empty() {
                format!("{SKILLS_PREFIX} You are not in a party.")
            } else {
                let names: Vec<String> = members.iter().map(ToString::to_string).collect();
                format!("{SKILLS_PREFIX} Party members: {}", names.join(", "))
            };
            sink.send_message(&message);
            return CommandResult::Ok(Some(message));
        }
        Some("create") => service
            .create_party(player)
            .map(|()| format!("{SKILLS_PREFIX} Party created.")),
        Some("join") => {
            let Some(raw) = ctx.args.get(1) else {
                return CommandResult::Usage("/party join <player>".to_owned());
            };
            let Some(target) = resolve_player(server, raw) else {
                let message = format!("{SKILLS_PREFIX} Unknown player '{raw}'.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let leader = service.party_of(target).unwrap_or(target);
            service
                .join_party(leader, player)
                .map(|()| format!("{SKILLS_PREFIX} Joined the party of {leader}."))
        }
        Some("leave") => {
            if service.leave_party(player) {
                Ok(format!("{SKILLS_PREFIX} Left your party."))
            } else {
                Err(SkillError::NotInParty)
            }
        }
        Some(other) => {
            let message = format!("{SKILLS_PREFIX} Unknown subcommand '{other}'.");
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
            let message = format!("{SKILLS_PREFIX} {err}");
            sink.send_message(&message);
            CommandResult::Error(message)
        }
    }
}

fn register_commands(ctx: &mut PluginContext<'_>, service: Arc<SkillsService>) -> SdkResult<()> {
    let skills_service = Arc::clone(&service);
    ctx.register_command(
        CommandSpec::new("skills")
            .description("Show your RPG skill levels and active abilities")
            .usage("/skills [abilities|ability <name>]")
            .subcommand(CommandSpec::new("abilities"))
            .subcommand(CommandSpec::new("ability").arg(ArgSpec::required("ability"))),
        Box::new(move |command_ctx, _server, sink| {
            handle_skills_command(&skills_service, command_ctx, sink)
        }),
    )?;
    let party_service = Arc::clone(&service);
    ctx.register_command(
        CommandSpec::new("party")
            .description("Manage your XP-sharing party")
            .usage("/party <create|join|leave|info>")
            .subcommand(CommandSpec::new("create"))
            .subcommand(
                CommandSpec::new("join")
                    .arg(ArgSpec::required("player").with_type(ArgumentType::Word)),
            )
            .subcommand(CommandSpec::new("leave"))
            .subcommand(CommandSpec::new("info")),
        Box::new(move |command_ctx, server, sink| {
            handle_party_command(&party_service, command_ctx, server, sink)
        }),
    )?;
    let top_service = Arc::clone(&service);
    ctx.register_command(
        CommandSpec::new("mctop")
            .description("Show the skill leaderboard")
            .usage("/mctop [skill]")
            .arg(ArgSpec::optional("skill")),
        Box::new(move |command_ctx, _server, sink| {
            handle_mctop_command(&top_service, command_ctx, sink)
        }),
    )?;
    let admin_service = Arc::clone(&service);
    ctx.register_command(
        CommandSpec::new("skillsadmin")
            .permission(ADMIN_PERMISSION)
            .description("Manage skills config, xp and resets")
            .usage("/skillsadmin <reload|grant|set|reset|status>")
            .subcommand(CommandSpec::new("reload"))
            .subcommand(
                CommandSpec::new("grant")
                    .arg(ArgSpec::required("player").with_type(ArgumentType::Word))
                    .arg(ArgSpec::required("skill").with_type(ArgumentType::Word))
                    .arg(ArgSpec::required("amount")),
            )
            .subcommand(
                CommandSpec::new("set")
                    .arg(ArgSpec::required("player").with_type(ArgumentType::Word))
                    .arg(ArgSpec::required("skill").with_type(ArgumentType::Word))
                    .arg(ArgSpec::required("amount")),
            )
            .subcommand(
                CommandSpec::new("reset")
                    .arg(ArgSpec::required("player").with_type(ArgumentType::Word)),
            )
            .subcommand(CommandSpec::new("status")),
        Box::new(move |command_ctx, server, sink| {
            handle_skills_admin_command(&admin_service, command_ctx, server, sink)
        }),
    )?;
    Ok(())
}

fn tree_feller_targets(
    server: &mut dyn sunrise_plugin_sdk::prelude::ServerContext,
    world: &sunrise_plugin_sdk::identity::WorldId,
    origin: sunrise_plugin_sdk::spatial::BlockPos,
) -> Vec<sunrise_plugin_sdk::spatial::BlockPos> {
    let mut targets = Vec::new();
    let _ = server.with_world(world, &mut |world| {
        let mut visited = BTreeSet::new();
        let mut queue = std::collections::VecDeque::new();
        visited.insert((origin.x, origin.y, origin.z));
        queue.push_back(origin);
        while let Some(pos) = queue.pop_front() {
            if targets.len() >= 16 {
                break;
            }
            for (dx, dy, dz) in [
                (1, 0, 0),
                (-1, 0, 0),
                (0, 1, 0),
                (0, -1, 0),
                (0, 0, 1),
                (0, 0, -1),
            ] {
                let next = pos.offset(dx, dy, dz);
                if !visited.insert((next.x, next.y, next.z)) {
                    continue;
                }
                let key = world
                    .get_block(next)
                    .material
                    .key()
                    .key()
                    .to_ascii_lowercase();
                if key.ends_with("_log") || key.ends_with("_wood") || key.ends_with("_stem") {
                    if world
                        .set_block(next, sunrise_plugin_sdk::world::BlockState::air())
                        .is_ok()
                    {
                        targets.push(next);
                    }
                    queue.push_back(next);
                }
            }
        }
    });
    targets
}

fn giga_drill_targets(
    server: &mut dyn sunrise_plugin_sdk::prelude::ServerContext,
    world: &sunrise_plugin_sdk::identity::WorldId,
    origin: sunrise_plugin_sdk::spatial::BlockPos,
) -> Vec<sunrise_plugin_sdk::spatial::BlockPos> {
    let mut targets = Vec::new();
    let _ = server.with_world(world, &mut |world| {
        for dx in -1..=1 {
            for dz in -1..=1 {
                if dx == 0 && dz == 0 {
                    continue;
                }
                let next = origin.offset(dx, 0, dz);
                let key = world.get_block(next).material.key().key().to_owned();
                if skill_for_block(&key) == Some(Skill::Mining)
                    && world
                        .set_block(next, sunrise_plugin_sdk::world::BlockState::air())
                        .is_ok()
                {
                    targets.push(next);
                }
            }
        }
    });
    targets
}

fn register_events(ctx: &mut PluginContext<'_>, service: Arc<SkillsService>) {
    let break_service = Arc::clone(&service);
    ctx.subscribe::<BlockBreakEvent>(EventPriority::Normal, move |event, server| {
        if event.cancelled {
            return;
        }
        let key = event.block.material.key().key().to_owned();
        let Some(skill) = skill_for_block(&key) else {
            return;
        };
        let base = base_xp_for_block(&key);
        let now = break_service.current_time_ms();
        let online = server.online_player_ids();
        let player = event.player;
        let mut extra_percent = 100;
        if skill == Skill::Mining
            && break_service.is_ability_active(player, ActiveAbility::SuperBreaker, now)
        {
            extra_percent = 200;
        }
        let tree_targets = if skill == Skill::Woodcutting
            && break_service.is_ability_active(player, ActiveAbility::TreeFeller, now)
        {
            tree_feller_targets(server, &event.world, event.pos)
        } else {
            Vec::new()
        };
        let drill_targets = if skill == Skill::Mining
            && break_service.is_ability_active(player, ActiveAbility::GigaDrill, now)
        {
            giga_drill_targets(server, &event.world, event.pos)
        } else {
            Vec::new()
        };
        if break_service
            .hook_xp_scaled(player, skill, base, extra_percent, now)
            .is_some()
        {
            break_service.share_party_xp(player, skill, base, &online, now);
        }
        for _ in tree_targets.into_iter().chain(drill_targets) {
            if break_service
                .hook_xp_scaled(player, skill, base, 100, now)
                .is_some()
            {
                break_service.share_party_xp(player, skill, base, &online, now);
            }
        }
    });
    let craft_service = Arc::clone(&service);
    ctx.subscribe::<CraftItemEvent>(EventPriority::Normal, move |event, server| {
        if event.cancelled {
            return;
        }
        let Some(result) = event.result.as_ref() else {
            return;
        };
        let key = result.material.key().key().to_owned();
        if let Some(skill) = skill_for_crafted(&key) {
            let now = craft_service.current_time_ms();
            if craft_service.hook_xp(event.player, skill, 3).is_some() {
                let online = server.online_player_ids();
                craft_service.share_party_xp(event.player, skill, 3, &online, now);
            }
        }
    });
    let berserk_service = Arc::clone(&service);
    ctx.subscribe::<EntityDamageByEntityEvent>(EventPriority::Normal, move |event, server| {
        if event.cancelled {
            return;
        }
        let Some(player) = server.player_by_entity(event.damager_id) else {
            return;
        };
        let now = berserk_service.current_time_ms();
        if berserk_service.is_ability_active(player, ActiveAbility::Berserk, now) {
            event.damage *= 1.5;
            event.final_damage *= 1.5;
        }
    });
}

impl Plugin for SunriseSkillsPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let config_result = {
            let store = ctx.config();
            let loaded = load_config(&store);
            if !store.exists(CONFIG_PATH) {
                let config = SkillsConfig::default().normalized();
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
    use sunrise_plugin_sdk::server::Server;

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
    use sunrise_plugin_sdk::config::MemoryConfigStore;
    use sunrise_plugin_sdk::event::dispatch_event;
    use sunrise_plugin_sdk::events::block::BlockBreakEvent;
    use sunrise_plugin_sdk::identity::WorldId;
    use sunrise_plugin_sdk::item::MaterialId;
    use sunrise_plugin_sdk::live_host::LiveServerHost;
    use sunrise_plugin_sdk::manager::{PluginManager, PluginState};
    use sunrise_plugin_sdk::spatial::BlockPos;
    use sunrise_plugin_sdk::world::BlockState;

    fn ok<T, E: fmt::Display>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("unexpected error: {err}"),
        }
    }

    fn temp_data_dir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("sunrise-skills-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn xp_curve_and_level_conversion() {
        assert_eq!(xp_to_next_level(1), 100);
        assert_eq!(xp_to_next_level(2), 175);
        assert_eq!(xp_to_next_level(MAX_LEVEL), 0);
        assert_eq!(xp_for_level(1), 0);
        assert_eq!(xp_for_level(2), 100);
        assert_eq!(xp_for_level(3), 275);
        assert_eq!(level_from_xp(0), (1, 0));
        assert_eq!(level_from_xp(99), (1, 99));
        assert_eq!(level_from_xp(100), (2, 0));
        assert_eq!(level_from_xp(274), (2, 174));
        assert_eq!(level_from_xp(275), (3, 0));
        assert_eq!(level_from_xp(u64::MAX).0, MAX_LEVEL);
        assert_eq!(
            xp_for_level(MAX_LEVEL),
            (1..MAX_LEVEL).map(xp_to_next_level).sum::<u64>()
        );
    }

    #[test]
    fn perks_and_passives_unlock_by_level() {
        assert!(active_perks(Skill::Mining, 5).is_empty());
        assert_eq!(active_perks(Skill::Mining, 10).len(), 1);
        assert_eq!(active_perks(Skill::Mining, 50).len(), 2);
        assert_eq!(active_perks(Skill::Mining, MAX_LEVEL).len(), 3);
        assert_eq!(passive_bonus_percent(Skill::Mining, 1), 0);
        assert_eq!(passive_bonus_percent(Skill::Combat, 11), 10);
        assert!(passive_bonus_percent(Skill::Fishing, MAX_LEVEL) > 0);
    }

    #[test]
    fn grant_xp_levels_up_and_reports() {
        let service = SkillsService::new();
        let player = PlayerId::new(42);
        assert_eq!(
            service.grant_xp(player, Skill::Mining, 0).unwrap_err_ok(),
            SkillError::ZeroXp
        );
        assert_eq!(
            service
                .grant_xp(player, Skill::Mining, MAX_GRANT_XP + 1)
                .unwrap_err_ok(),
            SkillError::XpTooLarge
        );
        let first = ok(service.grant_xp(player, Skill::Mining, 60));
        assert_eq!(first.level, 1);
        assert!(!first.leveled_up);
        assert_eq!(first.xp_within_level, 60);
        let second = ok(service.grant_xp(player, Skill::Mining, 90));
        assert_eq!(second.level, 2);
        assert!(second.leveled_up);
        assert_eq!(second.levels_gained, 1);
        assert_eq!(second.xp_within_level, 50);
        assert_eq!(service.skill_xp(player, Skill::Mining), 150);
        let view = service.player_skills(player);
        assert_eq!(view.total_xp, 150);
        assert_eq!(view.total_level, 2 + 5);
        assert_eq!(view.skills[&Skill::Mining].level, 2);
        assert_eq!(view.skills[&Skill::Archery].xp, 0);
        assert_eq!("mining".parse::<Skill>(), Ok(Skill::Mining));
        assert_eq!("nope".parse::<Skill>(), Err(SkillError::UnknownSkill));
    }

    #[test]
    fn leaderboard_and_snapshot() {
        let service = SkillsService::new();
        let alice = PlayerId::new(1);
        let bob = PlayerId::new(2);
        ok(service.grant_xp(alice, Skill::Mining, 500));
        ok(service.grant_xp(bob, Skill::Combat, 900));
        let board = service.leaderboard(None, 5);
        assert_eq!(board[0].0, bob);
        assert_eq!(board.len(), 2);
        let mining = service.leaderboard(Some(Skill::Mining), 5);
        assert_eq!(mining.len(), 1);
        assert_eq!(mining[0].0, alice);
        let snapshot = service.panel_snapshot();
        assert_eq!(snapshot.plugin, PLUGIN_NAME);
        assert_eq!(snapshot.players, 2);
        assert_eq!(snapshot.total_xp, 1400);
        assert_eq!(snapshot.per_skill_xp[&Skill::Mining], 500);
        let json = service.panel_snapshot_json();
        let value: serde_json::Value = ok(serde_json::from_str(&json));
        assert_eq!(value["plugin"], PLUGIN_NAME);
        assert_eq!(value["players"], 2);
        assert_eq!(value["highest_level"], 5);
        let _ = format!("{:?}", service.panel_descriptor());
    }

    #[test]
    fn config_admin_ops_and_perk_bonus() {
        let service = SkillsService::new();
        let player = PlayerId::new(11);
        ok(service.set_xp(player, Skill::Mining, 10_000));
        assert!(service.perk_bonus_percent(player, Skill::Mining) > 0);
        let before = service.skill_xp(player, Skill::Mining);
        let progress = ok(service
            .hook_xp(player, Skill::Mining, 10)
            .ok_or("expected progress"));
        assert!(progress.xp > before + 10);
        assert!(service.reset_player(player));
        assert!(!service.reset_player(player));
        let store = MemoryConfigStore::new();
        let config = SkillsConfig {
            xp_multiplier_percent: 250,
            perk_bonus_enabled: false,
            ..SkillsConfig::default()
        };
        ok(save_config(&store, &config));
        assert_eq!(ok(load_config(&store)), config);
        ok(service.reload_config(&store));
        assert_eq!(service.perk_bonus_percent(player, Skill::Mining), 0);
        let progress = ok(service
            .hook_xp(player, Skill::Mining, 10)
            .ok_or("expected progress"));
        assert_eq!(progress.xp, 25);
        assert_eq!(skill_for_block("oak_log"), Some(Skill::Woodcutting));
        assert_eq!(skill_for_block("diamond_ore"), Some(Skill::Mining));
        assert_eq!(skill_for_block("wheat"), Some(Skill::Herbalism));
        assert!(skill_for_block("glass").is_none());
    }

    #[test]
    fn crash_restart_restores_skill_xp() {
        let dir =
            std::env::temp_dir().join(format!("sunrise-skills-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ok(std::fs::create_dir_all(&dir));
        let service = SkillsService::new();
        service.set_data_dir(dir.clone());
        let player = PlayerId::new(5);
        ok(service.grant_xp(player, Skill::Mining, 500));
        ok(service.grant_xp(player, Skill::Fishing, 120));
        ok(service.persist_state());
        let restarted = SkillsService::new();
        restarted.set_data_dir(dir.clone());
        assert!(ok(restarted.load_state()));
        assert_eq!(restarted.skill_xp(player, Skill::Mining), 500);
        assert_eq!(restarted.skill_xp(player, Skill::Fishing), 120);
        assert_eq!(restarted.panel_snapshot().total_xp, 620);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn block_break_hook_grants_skill_xp() {
        let dir = temp_data_dir("block_break_hook_grants_skill_xp");
        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        let mut manager = PluginManager::new();
        let plugin = SunriseSkillsPlugin::new();
        let service = plugin.service();
        assert!(manager.register(Box::new(plugin)).is_ok());
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let world = ok(WorldId::new("overworld"));
        let player = PlayerId::new(3);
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
        assert!(service.skill_xp(player, Skill::Mining) > 0);
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn active_abilities_unlock_cooldowns_and_effects() {
        let now = Arc::new(std::sync::atomic::AtomicU64::new(1_000));
        let clock_now = Arc::clone(&now);
        let service = SkillsService::with_clock(Arc::new(move || {
            clock_now.load(std::sync::atomic::Ordering::SeqCst)
        }));
        let player = PlayerId::new(21);
        assert_eq!(
            service
                .activate_ability(player, ActiveAbility::SuperBreaker, 1_000)
                .unwrap_err_ok(),
            SkillError::AbilityLocked
        );
        ok(service.set_xp(player, Skill::Mining, xp_for_level(10)));
        let activation = ok(service.activate_ability(player, ActiveAbility::SuperBreaker, 1_000));
        assert_eq!(activation.expires_at_ms, 11_000);
        assert!(service.is_ability_active(player, ActiveAbility::SuperBreaker, 5_000));
        assert_eq!(
            service
                .activate_ability(player, ActiveAbility::SuperBreaker, 2_000)
                .unwrap_err_ok(),
            SkillError::AbilityOnCooldown(59_000)
        );
        assert!(!service.is_ability_active(player, ActiveAbility::SuperBreaker, 11_000));
        ok(service.activate_ability(player, ActiveAbility::SuperBreaker, 61_000));
        assert_eq!(service.panel_snapshot().abilities_activated, 2);
        assert_eq!(
            "super_breaker".parse::<ActiveAbility>(),
            Ok(ActiveAbility::SuperBreaker)
        );
        assert_eq!(
            "nope".parse::<ActiveAbility>(),
            Err(SkillError::UnknownAbility)
        );
    }

    #[test]
    fn party_xp_sharing_and_management() {
        let service = SkillsService::new();
        let leader = PlayerId::new(1);
        let member = PlayerId::new(2);
        let outsider = PlayerId::new(3);
        assert_eq!(service.create_party(leader), Ok(()));
        assert_eq!(
            service.create_party(leader),
            Err(SkillError::AlreadyInParty)
        );
        assert_eq!(service.join_party(leader, member), Ok(()));
        assert_eq!(service.party_members(leader), vec![leader, member]);
        assert_eq!(service.party_of(member), Some(leader));
        let shared =
            service.share_party_xp(leader, Skill::Mining, 100, &[leader, member, outsider], 0);
        assert_eq!(shared.len(), 1);
        assert_eq!(shared[0].0, member);
        assert_eq!(service.skill_xp(member, Skill::Mining), 25);
        assert_eq!(service.skill_xp(outsider, Skill::Mining), 0);
        assert_eq!(service.panel_snapshot().party_xp_shared, 1);
        assert!(service.leave_party(leader));
        assert_eq!(service.party_of(member), Some(member));
        assert!(!service.leave_party(outsider));
    }

    #[test]
    fn tree_feller_breaks_connected_logs_and_shares_party_xp() {
        let dir = temp_data_dir("tree_feller");
        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        let world = ok(WorldId::new("overworld"));
        ok(host.server_mut().create_world(&world));
        let player = PlayerId::new(31);
        let partner = PlayerId::new(32);
        host.server_mut()
            .add_player(sunrise_plugin_sdk::player::MockPlayer::new(
                player,
                "Alice",
                sunrise_plugin_sdk::spatial::Location::at(world.clone(), 0.0, 64.0, 0.0),
            ));
        host.server_mut()
            .add_player(sunrise_plugin_sdk::player::MockPlayer::new(
                partner,
                "Bob",
                sunrise_plugin_sdk::spatial::Location::at(world.clone(), 0.0, 64.0, 0.0),
            ));
        let mut manager = PluginManager::new();
        let plugin = SunriseSkillsPlugin::new();
        let service = plugin.service();
        assert!(manager.register(Box::new(plugin)).is_ok());
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        ok(service.set_xp(player, Skill::Woodcutting, xp_for_level(10)));
        ok(service.create_party(player));
        ok(service.join_party(player, partner));
        ok(service.activate_ability_now(player, ActiveAbility::TreeFeller));
        host.server_mut().with_world(&world, &mut |w| {
            let _ = w.set_block(
                BlockPos::new(1, 64, 0),
                BlockState::new(MaterialId::vanilla("oak_log")),
            );
            let _ = w.set_block(
                BlockPos::new(2, 64, 0),
                BlockState::new(MaterialId::vanilla("oak_log")),
            );
        });
        let mut event = BlockBreakEvent {
            pos: BlockPos::new(0, 64, 0),
            world: world.clone(),
            block: BlockState::new(MaterialId::vanilla("oak_log")),
            player,
            drop_items: true,
            exp_to_drop: 0,
            cancelled: false,
        };
        ok(dispatch_event(&mut host, &mut event));
        let mut air_count = 0;
        host.server_mut().with_world(&world, &mut |w| {
            if w.get_block(BlockPos::new(1, 64, 0)).material.key().key() == "air" {
                air_count += 1;
            }
            if w.get_block(BlockPos::new(2, 64, 0)).material.key().key() == "air" {
                air_count += 1;
            }
        });
        assert_eq!(air_count, 2);
        assert!(service.skill_xp(player, Skill::Woodcutting) > 8);
        assert!(service.skill_xp(partner, Skill::Woodcutting) > 0);
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_restart_restores_abilities_and_parties() {
        let dir = temp_data_dir("restart_abilities");
        let service = SkillsService::new();
        service.set_data_dir(dir.clone());
        let player = PlayerId::new(5);
        let member = PlayerId::new(6);
        ok(service.set_xp(player, Skill::Mining, xp_for_level(10)));
        ok(service.create_party(player));
        ok(service.join_party(player, member));
        ok(service.activate_ability(player, ActiveAbility::SuperBreaker, 1_000));
        ok(service.persist_state());
        let restarted = SkillsService::new();
        restarted.set_data_dir(dir.clone());
        assert!(ok(restarted.load_state()));
        assert_eq!(restarted.party_members(player), vec![player, member]);
        assert_eq!(restarted.panel_snapshot().abilities_activated, 1);
        assert!(
            restarted.ability_cooldown_remaining(player, ActiveAbility::SuperBreaker, 2_000) > 0
        );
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
                .register(Box::new(SunriseSkillsPlugin::new()))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
