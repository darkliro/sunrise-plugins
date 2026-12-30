#![forbid(unsafe_code)]
//! `sunrise-crates`: virtual/physical keys, weighted loot crates, preview and history.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::brigadier::ArgumentType;
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::config::ConfigStore;
use sunrise_plugin_sdk::error::SdkResult;
use sunrise_plugin_sdk::event::EventPriority;
use sunrise_plugin_sdk::events::player::{InteractAction, PlayerInteractEvent};
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::item::{ItemStack, MAX_STACK_SIZE, MaterialId};
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext, ServerContext};

pub const PLUGIN_NAME: &str = "sunrise-crates";
pub const ADMIN_PERMISSION: &str = "sunrise.crates.admin";
pub const CONFIG_PATH: &str = "crates.toml";
pub const STATE_FILE: &str = "crates-state.json";
const STATE_VERSION: u32 = 1;
pub const CRATES_PREFIX: &str = "[Crates]";
pub const MAX_HISTORY: usize = 100;
pub const MAX_ENTRIES_PER_CRATE: usize = 64;

mod storage;
use crate::storage::{atomic_write, confined_read_path, confined_write_path};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyKind {
    Physical,
    Virtual,
}

impl KeyKind {
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.to_ascii_lowercase().as_str() {
            "physical" => Some(Self::Physical),
            "virtual" => Some(Self::Virtual),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LootEntry {
    pub id: String,
    pub name: String,
    pub weight: u64,
    pub quantity: u32,
    pub rare: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrateDefinition {
    pub id: String,
    pub name: String,
    pub entries: Vec<LootEntry>,
}

impl CrateDefinition {
    #[must_use]
    pub fn total_weight(&self) -> u64 {
        self.entries.iter().map(|entry| entry.weight).sum()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CratesConfig {
    pub crates: Vec<CrateDefinition>,
    pub broadcasts_enabled: bool,
    pub pity_threshold: u32,
    pub bulk_open_max: u32,
    pub block_bindings: BTreeMap<String, String>,
}

impl Default for CratesConfig {
    fn default() -> Self {
        Self {
            crates: vec![CrateDefinition {
                id: "common".to_owned(),
                name: "Common Crate".to_owned(),
                entries: vec![
                    LootEntry {
                        id: "bread".to_owned(),
                        name: "Bread".to_owned(),
                        weight: 70,
                        quantity: 4,
                        rare: false,
                    },
                    LootEntry {
                        id: "diamond".to_owned(),
                        name: "Diamond".to_owned(),
                        weight: 30,
                        quantity: 1,
                        rare: true,
                    },
                ],
            }],
            broadcasts_enabled: true,
            pity_threshold: 10,
            bulk_open_max: 10,
            block_bindings: BTreeMap::new(),
        }
    }
}

impl CratesConfig {
    #[must_use]
    pub fn normalized(mut self) -> Self {
        self.pity_threshold = self.pity_threshold.min(1_000);
        self.bulk_open_max = self.bulk_open_max.clamp(1, 100);
        self
    }
}

pub fn load_config(store: &dyn ConfigStore) -> SdkResult<CratesConfig> {
    match store.load_raw(CONFIG_PATH)? {
        Some(raw) => toml::from_str::<CratesConfig>(&raw)
            .map(CratesConfig::normalized)
            .map_err(|err| {
                sunrise_plugin_sdk::error::SdkError::ConfigError(format!(
                    "invalid {CONFIG_PATH}: {err}"
                ))
            }),
        None => Ok(CratesConfig::default().normalized()),
    }
}

pub fn save_config(store: &dyn ConfigStore, config: &CratesConfig) -> SdkResult<()> {
    let normalized = config.clone().normalized();
    let raw = toml::to_string(&normalized).map_err(|err| {
        sunrise_plugin_sdk::error::SdkError::ConfigError(format!(
            "failed to render {CONFIG_PATH}: {err}"
        ))
    })?;
    store.save_raw(CONFIG_PATH, &raw)
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct PreviewEntry {
    pub id: String,
    pub name: String,
    pub weight: u64,
    pub chance_percent: f64,
    pub quantity: u32,
    pub rare: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyBalance {
    pub physical_keys: u32,
    pub virtual_keys: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenRecord {
    pub player: PlayerId,
    pub crate_id: String,
    pub key_kind: KeyKind,
    pub reward_id: String,
    pub reward_name: String,
    pub quantity: u32,
    pub rare: bool,
    #[serde(default)]
    pub rerolled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CrateError {
    InvalidCrateId,
    CrateAlreadyExists,
    UnknownCrate,
    InvalidLoot,
    InvalidAmount,
    NoKey,
    UnknownKeyKind,
    EntropyUnavailable,
    NoRerollTarget,
    BulkTooLarge,
}

impl fmt::Display for CrateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCrateId => f.write_str("crate id must be alphanumeric, '_' or '-'"),
            Self::CrateAlreadyExists => f.write_str("a crate with that id already exists"),
            Self::UnknownCrate => f.write_str("crate was not found"),
            Self::InvalidLoot => f.write_str(
                "crate needs between 1 and 64 loot entries with positive weight and quantity",
            ),
            Self::InvalidAmount => f.write_str("amount must be greater than zero"),
            Self::NoKey => f.write_str("no matching crate key available"),
            Self::UnknownKeyKind => f.write_str("key kind must be physical or virtual"),
            Self::EntropyUnavailable => f.write_str("secure random source is unavailable"),
            Self::NoRerollTarget => f.write_str("no previous opening to reroll for that crate"),
            Self::BulkTooLarge => f.write_str("bulk open count exceeds the configured maximum"),
        }
    }
}

impl std::error::Error for CrateError {}

fn splitmix64(mut state: u64) -> u64 {
    state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn secure_random_u64() -> Result<u64, CrateError> {
    let mut file =
        std::fs::File::open("/dev/urandom").map_err(|_| CrateError::EntropyUnavailable)?;
    let mut bytes = [0u8; 8];
    file.read_exact(&mut bytes)
        .map_err(|_| CrateError::EntropyUnavailable)?;
    Ok(u64::from_be_bytes(bytes))
}

fn validate_crate_definition(definition: &CrateDefinition) -> Result<(), CrateError> {
    let valid_id = !definition.id.is_empty()
        && definition.id.len() <= 32
        && definition
            .id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !valid_id {
        return Err(CrateError::InvalidCrateId);
    }
    if definition.entries.is_empty() || definition.entries.len() > MAX_ENTRIES_PER_CRATE {
        return Err(CrateError::InvalidLoot);
    }
    if definition
        .entries
        .iter()
        .any(|entry| entry.weight == 0 || entry.quantity == 0 || entry.id.trim().is_empty())
    {
        return Err(CrateError::InvalidLoot);
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    crates: Vec<CrateDefinition>,
    #[serde(default)]
    keys: BTreeMap<PlayerId, KeyBalance>,
    #[serde(default)]
    history: Vec<OpenRecord>,
    #[serde(default)]
    total_opens: u64,
    #[serde(default)]
    physical_keys_issued: u64,
    #[serde(default)]
    virtual_keys_issued: u64,
    #[serde(default)]
    broadcasts_sent: u64,
    #[serde(default)]
    pity: BTreeMap<PlayerId, BTreeMap<String, u32>>,
    #[serde(default)]
    pity_triggers: u64,
    #[serde(default)]
    bulk_opens: u64,
    #[serde(default)]
    rerolls: u64,
    #[serde(default)]
    pity_threshold: u32,
    #[serde(default)]
    bulk_open_max: u32,
    #[serde(default)]
    block_bindings: BTreeMap<String, String>,
}

struct CrateState {
    crates: BTreeMap<String, CrateDefinition>,
    keys: BTreeMap<PlayerId, KeyBalance>,
    history: VecDeque<OpenRecord>,
    total_opens: u64,
    physical_keys_issued: u64,
    virtual_keys_issued: u64,
    broadcasts_sent: u64,
    broadcasts_enabled: bool,
    pity_threshold: u32,
    bulk_open_max: u32,
    block_bindings: BTreeMap<String, String>,
    pity: BTreeMap<PlayerId, BTreeMap<String, u32>>,
    pity_triggers: u64,
    bulk_opens: u64,
    rerolls: u64,
    revision: u64,
}

pub struct CratesService {
    state: Mutex<CrateState>,
    data_dir: Mutex<Option<PathBuf>>,
    write_lock: Arc<Mutex<()>>,
    last_written_revision: Arc<Mutex<u64>>,
}

impl CratesService {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(CrateState {
                crates: BTreeMap::new(),
                keys: BTreeMap::new(),
                history: VecDeque::new(),
                total_opens: 0,
                physical_keys_issued: 0,
                virtual_keys_issued: 0,
                broadcasts_sent: 0,
                broadcasts_enabled: true,
                pity_threshold: 10,
                bulk_open_max: 10,
                block_bindings: BTreeMap::new(),
                pity: BTreeMap::new(),
                pity_triggers: 0,
                bulk_opens: 0,
                rerolls: 0,
                revision: 0,
            }),
            data_dir: Mutex::new(None),
            write_lock: Arc::new(Mutex::new(())),
            last_written_revision: Arc::new(Mutex::new(0)),
        }
    }

    pub fn set_data_dir(&self, dir: PathBuf) {
        *self.data_dir.lock().unwrap_or_else(PoisonError::into_inner) = Some(dir);
    }

    fn lock(&self) -> MutexGuard<'_, CrateState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[must_use]
    pub fn config(&self) -> CratesConfig {
        let state = self.lock();
        CratesConfig {
            crates: state.crates.values().cloned().collect(),
            broadcasts_enabled: state.broadcasts_enabled,
            pity_threshold: state.pity_threshold,
            bulk_open_max: state.bulk_open_max,
            block_bindings: state.block_bindings.clone(),
        }
    }

    pub fn apply_config(&self, config: CratesConfig) -> Result<(), CrateError> {
        for definition in &config.crates {
            validate_crate_definition(definition)?;
        }
        let config = config.normalized();
        let mut state = self.lock();
        state.broadcasts_enabled = config.broadcasts_enabled;
        state.pity_threshold = config.pity_threshold;
        state.bulk_open_max = config.bulk_open_max;
        state.block_bindings = config.block_bindings;
        for definition in config.crates {
            state.crates.insert(definition.id.clone(), definition);
        }
        state.revision = state.revision.saturating_add(1);
        Ok(())
    }

    pub fn reload_config(&self, store: &dyn ConfigStore) -> SdkResult<CratesConfig> {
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
                crates: state.crates.values().cloned().collect(),
                keys: state.keys.clone(),
                history: state.history.iter().cloned().collect(),
                total_opens: state.total_opens,
                physical_keys_issued: state.physical_keys_issued,
                virtual_keys_issued: state.virtual_keys_issued,
                broadcasts_sent: state.broadcasts_sent,
                pity: state.pity.clone(),
                pity_triggers: state.pity_triggers,
                bulk_opens: state.bulk_opens,
                rerolls: state.rerolls,
                pity_threshold: state.pity_threshold,
                bulk_open_max: state.bulk_open_max,
                block_bindings: state.block_bindings.clone(),
            },
        ))
    }

    /// Restores crates, key balances, history and counters after a crash or restart.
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
        let mut crates = BTreeMap::new();
        for definition in stored.crates {
            if validate_crate_definition(&definition).is_ok() {
                crates.insert(definition.id.clone(), definition);
            }
        }
        let mut state = self.lock();
        state.crates = crates;
        state.keys = stored.keys;
        state.history = stored.history.into_iter().collect();
        while state.history.len() > MAX_HISTORY {
            let _ = state.history.pop_front();
        }
        state.total_opens = stored.total_opens;
        state.physical_keys_issued = stored.physical_keys_issued;
        state.virtual_keys_issued = stored.virtual_keys_issued;
        state.broadcasts_sent = stored.broadcasts_sent;
        state.pity = stored.pity;
        state.pity_triggers = stored.pity_triggers;
        state.bulk_opens = stored.bulk_opens;
        state.rerolls = stored.rerolls;
        if stored.pity_threshold > 0 {
            state.pity_threshold = stored.pity_threshold;
        }
        if stored.bulk_open_max > 0 {
            state.bulk_open_max = stored.bulk_open_max;
        }
        state.block_bindings = stored.block_bindings;
        state.revision = state.revision.saturating_add(1);
        Ok(true)
    }

    /// Atomically persists crate state without holding the state mutex.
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

    pub fn register_crate(&self, definition: CrateDefinition) -> Result<(), CrateError> {
        validate_crate_definition(&definition)?;
        {
            let mut state = self.lock();
            if state.crates.contains_key(&definition.id) {
                return Err(CrateError::CrateAlreadyExists);
            }
            state.crates.insert(definition.id.clone(), definition);
            state.revision = state.revision.saturating_add(1);
        }
        self.persist_state_async();
        Ok(())
    }

    pub fn grant_key(
        &self,
        player: PlayerId,
        kind: KeyKind,
        amount: u32,
    ) -> Result<KeyBalance, CrateError> {
        if amount == 0 {
            return Err(CrateError::InvalidAmount);
        }
        let result = {
            let mut state = self.lock();
            let balance = state.keys.entry(player).or_insert(KeyBalance {
                physical_keys: 0,
                virtual_keys: 0,
            });
            match kind {
                KeyKind::Physical => {
                    balance.physical_keys = balance.physical_keys.saturating_add(amount);
                }
                KeyKind::Virtual => {
                    balance.virtual_keys = balance.virtual_keys.saturating_add(amount);
                }
            }
            let result = balance.clone();
            match kind {
                KeyKind::Physical => {
                    state.physical_keys_issued =
                        state.physical_keys_issued.saturating_add(u64::from(amount));
                }
                KeyKind::Virtual => {
                    state.virtual_keys_issued =
                        state.virtual_keys_issued.saturating_add(u64::from(amount));
                }
            }
            state.revision = state.revision.saturating_add(1);
            result
        };
        self.persist_state_async();
        Ok(result)
    }

    #[must_use]
    pub fn key_balance(&self, player: PlayerId) -> KeyBalance {
        self.lock()
            .keys
            .get(&player)
            .cloned()
            .unwrap_or(KeyBalance {
                physical_keys: 0,
                virtual_keys: 0,
            })
    }

    pub fn preview(&self, crate_id: &str) -> Result<Vec<PreviewEntry>, CrateError> {
        let state = self.lock();
        let definition = state.crates.get(crate_id).ok_or(CrateError::UnknownCrate)?;
        let total = definition.total_weight();
        if total == 0 {
            return Ok(Vec::new());
        }
        Ok(definition
            .entries
            .iter()
            .map(|entry| PreviewEntry {
                id: entry.id.clone(),
                name: entry.name.clone(),
                weight: entry.weight,
                chance_percent: (entry.weight as f64 / total as f64) * 100.0,
                quantity: entry.quantity,
                rare: entry.rare,
            })
            .collect())
    }

    /// Opens a crate with one key of `kind` using the OS CSPRNG.
    pub fn open(
        &self,
        player: PlayerId,
        crate_id: &str,
        kind: KeyKind,
    ) -> Result<OpenRecord, CrateError> {
        let seed = secure_random_u64()?;
        self.open_with_seed(player, crate_id, kind, seed)
    }

    fn open_locked(
        state: &mut CrateState,
        player: PlayerId,
        crate_id: &str,
        kind: KeyKind,
        roll_seed: u64,
        rerolled: bool,
    ) -> Result<OpenRecord, CrateError> {
        let definition = state
            .crates
            .get(crate_id)
            .ok_or(CrateError::UnknownCrate)?
            .clone();
        let total = definition.total_weight();
        if total == 0 {
            return Err(CrateError::InvalidLoot);
        }
        let balance = state.keys.entry(player).or_insert(KeyBalance {
            physical_keys: 0,
            virtual_keys: 0,
        });
        let slot = match kind {
            KeyKind::Physical => &mut balance.physical_keys,
            KeyKind::Virtual => &mut balance.virtual_keys,
        };
        if *slot == 0 {
            return Err(CrateError::NoKey);
        }
        *slot -= 1;

        let roll = splitmix64(roll_seed) % total;
        let mut cursor = 0u64;
        let mut chosen = None;
        for entry in &definition.entries {
            cursor = cursor.saturating_add(entry.weight);
            if roll < cursor {
                chosen = Some(entry.clone());
                break;
            }
        }
        let Some(mut entry) = chosen else {
            return Err(CrateError::InvalidLoot);
        };
        let threshold = state.pity_threshold;
        let current_pity = state
            .pity
            .get(&player)
            .and_then(|entries| entries.get(crate_id))
            .copied()
            .unwrap_or(0);
        let mut forced = false;
        if !entry.rare && threshold > 0 && current_pity.saturating_add(1) >= threshold {
            let rare_total: u64 = definition
                .entries
                .iter()
                .filter(|entry| entry.rare)
                .map(|entry| entry.weight)
                .sum();
            if rare_total > 0 {
                let rare_roll = splitmix64(roll_seed ^ 0x9e37_79b9_7f4a_7c15) % rare_total;
                let mut rare_cursor = 0u64;
                for candidate in definition.entries.iter().filter(|entry| entry.rare) {
                    rare_cursor = rare_cursor.saturating_add(candidate.weight);
                    if rare_roll < rare_cursor {
                        entry = candidate.clone();
                        forced = true;
                        break;
                    }
                }
            }
        }
        let pity_entry = state.pity.entry(player).or_default();
        if entry.rare {
            pity_entry.insert(crate_id.to_owned(), 0);
        } else {
            pity_entry.insert(crate_id.to_owned(), current_pity.saturating_add(1));
        }
        if forced {
            state.pity_triggers = state.pity_triggers.saturating_add(1);
        }
        if entry.rare && state.broadcasts_enabled {
            state.broadcasts_sent = state.broadcasts_sent.saturating_add(1);
        }
        let record = OpenRecord {
            player,
            crate_id: crate_id.to_owned(),
            key_kind: kind,
            reward_id: entry.id.clone(),
            reward_name: entry.name.clone(),
            quantity: entry.quantity,
            rare: entry.rare,
            rerolled,
        };
        state.total_opens = state.total_opens.saturating_add(1);
        state.history.push_back(record.clone());
        while state.history.len() > MAX_HISTORY {
            let _ = state.history.pop_front();
        }
        state.revision = state.revision.saturating_add(1);
        Ok(record)
    }

    /// Opens a crate with one key of `kind`; `roll_seed` selects deterministically (tests/repro).
    pub fn open_with_seed(
        &self,
        player: PlayerId,
        crate_id: &str,
        kind: KeyKind,
        roll_seed: u64,
    ) -> Result<OpenRecord, CrateError> {
        let record = {
            let mut state = self.lock();
            Self::open_locked(&mut state, player, crate_id, kind, roll_seed, false)?
        };
        self.persist_state_async();
        Ok(record)
    }

    /// Opens `count` crates atomically, consuming all keys up front.
    pub fn open_bulk(
        &self,
        player: PlayerId,
        crate_id: &str,
        kind: KeyKind,
        count: u32,
    ) -> Result<Vec<OpenRecord>, CrateError> {
        if count == 0 {
            return Err(CrateError::InvalidAmount);
        }
        let max = self.lock().bulk_open_max;
        if count > max {
            return Err(CrateError::BulkTooLarge);
        }
        let mut seeds = Vec::with_capacity(count as usize);
        for _ in 0..count {
            seeds.push(secure_random_u64()?);
        }
        self.open_bulk_with_seeds(player, crate_id, kind, &seeds)
    }

    /// Bulk open with explicit seeds (tests/repro); still validates configured max.
    pub fn open_bulk_with_seeds(
        &self,
        player: PlayerId,
        crate_id: &str,
        kind: KeyKind,
        seeds: &[u64],
    ) -> Result<Vec<OpenRecord>, CrateError> {
        if seeds.is_empty() {
            return Err(CrateError::InvalidAmount);
        }
        let count = u32::try_from(seeds.len()).map_err(|_| CrateError::BulkTooLarge)?;
        let records = {
            let mut state = self.lock();
            if count > state.bulk_open_max {
                return Err(CrateError::BulkTooLarge);
            }
            if !state.crates.contains_key(crate_id) {
                return Err(CrateError::UnknownCrate);
            }
            let balance = state.keys.get(&player).cloned().unwrap_or(KeyBalance {
                physical_keys: 0,
                virtual_keys: 0,
            });
            let available = match kind {
                KeyKind::Physical => balance.physical_keys,
                KeyKind::Virtual => balance.virtual_keys,
            };
            if available < count {
                return Err(CrateError::NoKey);
            }
            let mut records = Vec::with_capacity(seeds.len());
            for seed in seeds {
                records.push(Self::open_locked(
                    &mut state, player, crate_id, kind, *seed, false,
                )?);
            }
            state.bulk_opens = state.bulk_opens.saturating_add(u64::from(count));
            records
        };
        self.persist_state_async();
        Ok(records)
    }

    /// Rerolls a player's previous opening for `crate_id` using one key of `kind`.
    pub fn reroll_with_seed(
        &self,
        player: PlayerId,
        crate_id: &str,
        kind: KeyKind,
        roll_seed: u64,
    ) -> Result<OpenRecord, CrateError> {
        let record = {
            let mut state = self.lock();
            let has_target = state.history.iter().any(|record| {
                record.player == player && record.crate_id == crate_id && !record.rerolled
            });
            if !has_target {
                return Err(CrateError::NoRerollTarget);
            }
            let record = Self::open_locked(&mut state, player, crate_id, kind, roll_seed, true)?;
            state.rerolls = state.rerolls.saturating_add(1);
            record
        };
        self.persist_state_async();
        Ok(record)
    }

    pub fn reroll(
        &self,
        player: PlayerId,
        crate_id: &str,
        kind: KeyKind,
    ) -> Result<OpenRecord, CrateError> {
        let seed = secure_random_u64()?;
        self.reroll_with_seed(player, crate_id, kind, seed)
    }

    pub fn bind_block(
        &self,
        world: &str,
        x: i32,
        y: i32,
        z: i32,
        crate_id: &str,
    ) -> Result<(), CrateError> {
        {
            let mut state = self.lock();
            if !state.crates.contains_key(crate_id) {
                return Err(CrateError::UnknownCrate);
            }
            state
                .block_bindings
                .insert(format!("{world}:{x}:{y}:{z}"), crate_id.to_owned());
            state.revision = state.revision.saturating_add(1);
        }
        self.persist_state_async();
        Ok(())
    }

    pub fn unbind_block(&self, world: &str, x: i32, y: i32, z: i32) -> bool {
        let removed = {
            let mut state = self.lock();
            let removed = state
                .block_bindings
                .remove(&format!("{world}:{x}:{y}:{z}"))
                .is_some();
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

    #[must_use]
    pub fn bound_crate(&self, world: &str, x: i32, y: i32, z: i32) -> Option<String> {
        self.lock()
            .block_bindings
            .get(&format!("{world}:{x}:{y}:{z}"))
            .cloned()
    }

    #[must_use]
    pub fn pity_counter(&self, player: PlayerId, crate_id: &str) -> u32 {
        self.lock()
            .pity
            .get(&player)
            .and_then(|entries| entries.get(crate_id))
            .copied()
            .unwrap_or(0)
    }

    pub fn set_pity_threshold(&self, threshold: u32) -> Result<(), &'static str> {
        if threshold > 1_000 {
            return Err("pity threshold must be at most 1000");
        }
        {
            let mut state = self.lock();
            state.pity_threshold = threshold;
            state.revision = state.revision.saturating_add(1);
        }
        self.persist_state_async();
        Ok(())
    }

    #[must_use]
    pub fn history(&self, limit: usize) -> Vec<OpenRecord> {
        let state = self.lock();
        let start = state.history.len().saturating_sub(limit);
        state.history.iter().skip(start).cloned().collect()
    }

    #[must_use]
    pub fn panel_snapshot(&self) -> CratesPanelSnapshot {
        let state = self.lock();
        CratesPanelSnapshot {
            plugin: PLUGIN_NAME.to_owned(),
            crates: state.crates.len(),
            crate_ids: state.crates.keys().cloned().collect(),
            total_opens: state.total_opens,
            physical_keys_issued: state.physical_keys_issued,
            virtual_keys_issued: state.virtual_keys_issued,
            broadcasts_sent: state.broadcasts_sent,
            history_count: state.history.len(),
            pity_triggers: state.pity_triggers,
            bulk_opens: state.bulk_opens,
            rerolls: state.rerolls,
            bound_blocks: state.block_bindings.len(),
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
            .crates
            .values()
            .map(|crate_def| {
                format!(
                    "{}: {} entries, total weight {}",
                    crate_def.name,
                    crate_def.entries.len(),
                    crate_def.total_weight()
                )
            })
            .collect();
        PanelDescriptor::new(PLUGIN_NAME, Component::text("Sunrise Crates"))
            .with_revision(state.revision)
            .with_widgets(vec![
                PanelWidget::metric("crates", snapshot.crates as f64),
                PanelWidget::metric("total_opens", snapshot.total_opens as f64),
                PanelWidget::metric("physical_keys_issued", snapshot.physical_keys_issued as f64),
                PanelWidget::metric("virtual_keys_issued", snapshot.virtual_keys_issued as f64),
                PanelWidget::metric("broadcasts_sent", snapshot.broadcasts_sent as f64),
                PanelWidget::log(lines),
            ])
    }
}

impl Default for CratesService {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CratesPanelSnapshot {
    pub plugin: String,
    pub crates: usize,
    pub crate_ids: Vec<String>,
    pub total_opens: u64,
    pub physical_keys_issued: u64,
    pub virtual_keys_issued: u64,
    pub broadcasts_sent: u64,
    pub history_count: usize,
    pub pity_triggers: u64,
    pub bulk_opens: u64,
    pub rerolls: u64,
    pub bound_blocks: usize,
}

pub fn plugin_meta() -> PluginMeta {
    PluginMeta::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION")).with_api_version(ApiVersion::new(8, 0))
}

pub struct SunriseCratesPlugin {
    meta: PluginMeta,
    service: Arc<CratesService>,
}

impl SunriseCratesPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self::with_service(Arc::new(CratesService::new()))
    }

    #[must_use]
    pub fn with_service(service: Arc<CratesService>) -> Self {
        Self {
            meta: plugin_meta(),
            service,
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<CratesService> {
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

impl Default for SunriseCratesPlugin {
    fn default() -> Self {
        Self::new()
    }
}

fn deliver_reward_item(
    server: &mut dyn ServerContext,
    player: PlayerId,
    record: &OpenRecord,
) -> bool {
    let Ok(material) = MaterialId::parse(&record.reward_id) else {
        return false;
    };
    let mut remaining = record.quantity;
    let mut delivered = false;
    while remaining > 0 {
        let stack_size = remaining.min(u32::from(MAX_STACK_SIZE)) as u8;
        let Ok(stack) = ItemStack::new(material.clone(), stack_size) else {
            break;
        };
        let mut added = false;
        let _ = server.with_player(player, &mut |target| {
            if target
                .inventory_mut()
                .add_item(stack.clone(), MAX_STACK_SIZE)
                .is_none()
            {
                added = true;
            }
        });
        if !added {
            break;
        }
        delivered = true;
        remaining = remaining.saturating_sub(u32::from(stack_size));
    }
    delivered
}

fn open_and_deliver(
    service: &CratesService,
    server: &mut dyn ServerContext,
    player: PlayerId,
    crate_id: &str,
    kind: KeyKind,
) -> Result<(OpenRecord, bool), CrateError> {
    let record = service.open(player, crate_id, kind)?;
    let delivered = deliver_reward_item(server, player, &record);
    if record.rare && service.config().broadcasts_enabled {
        server.broadcast(&Component::text(format!(
            "{CRATES_PREFIX} {} opened {} and won {} x{}!",
            player, record.crate_id, record.reward_name, record.quantity
        )));
    }
    Ok((record, delivered))
}

fn open_bulk_and_deliver(
    service: &CratesService,
    server: &mut dyn ServerContext,
    player: PlayerId,
    crate_id: &str,
    kind: KeyKind,
    count: u32,
) -> Result<(Vec<OpenRecord>, usize), CrateError> {
    let records = service.open_bulk(player, crate_id, kind, count)?;
    let mut delivered = 0usize;
    for record in &records {
        if deliver_reward_item(server, player, record) {
            delivered += 1;
        }
        if record.rare && service.config().broadcasts_enabled {
            server.broadcast(&Component::text(format!(
                "{CRATES_PREFIX} {} opened {} and won {} x{}!",
                player, record.crate_id, record.reward_name, record.quantity
            )));
        }
    }
    Ok((records, delivered))
}

fn send_player_message(server: &mut dyn ServerContext, player: PlayerId, message: &str) {
    let component = Component::text(message);
    let _ = server.with_player(player, &mut |target| {
        target.send_component(&component);
    });
}

fn handle_crate_command(
    service: &CratesService,
    ctx: &CommandContext<'_>,
    server: &mut dyn ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    match ctx.args.first().map(String::as_str) {
        Some("preview") => {
            let Some(crate_id) = ctx.args.get(1) else {
                return CommandResult::Usage("/crate preview <crate_id>".to_owned());
            };
            match service.preview(crate_id) {
                Ok(entries) => {
                    let lines: Vec<String> = entries
                        .iter()
                        .map(|entry| {
                            format!(
                                "{} x{} ({:.1}%)",
                                entry.name, entry.quantity, entry.chance_percent
                            )
                        })
                        .collect();
                    let message = format!("{CRATES_PREFIX} {crate_id}: {}", lines.join(", "));
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{CRATES_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        Some("open") | Some("bulk") => {
            let (Some(crate_id), Some(raw_kind)) = (ctx.args.get(1), ctx.args.get(2)) else {
                return CommandResult::Usage(
                    "/crate open <crate_id> <virtual|physical> [count]".to_owned(),
                );
            };
            let Some(player) = ctx.actor.player_id() else {
                let message = format!("{CRATES_PREFIX} Player-only command.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let Some(kind) = KeyKind::parse(raw_kind) else {
                let message = format!("{CRATES_PREFIX} {}", CrateError::UnknownKeyKind);
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let count = match ctx.args.get(3) {
                Some(raw) => match raw.parse::<u32>() {
                    Ok(count) if count > 0 => count,
                    _ => {
                        let message = format!("{CRATES_PREFIX} Invalid amount.");
                        sink.send_message(&message);
                        return CommandResult::Error(message);
                    }
                },
                None => 1,
            };
            if count > 1 {
                return match open_bulk_and_deliver(service, server, player, crate_id, kind, count) {
                    Ok((records, delivered)) => {
                        let rare = records.iter().filter(|record| record.rare).count();
                        let message = format!(
                            "{CRATES_PREFIX} Opened {count} {crate_id} crates: {} delivered, {rare} rare.",
                            delivered
                        );
                        sink.send_message(&message);
                        CommandResult::Ok(Some(message))
                    }
                    Err(err) => {
                        let message = format!("{CRATES_PREFIX} {err}");
                        sink.send_message(&message);
                        CommandResult::Error(message)
                    }
                };
            }
            match open_and_deliver(service, server, player, crate_id, kind) {
                Ok((record, delivered)) => {
                    let message = format!(
                        "{CRATES_PREFIX} Opened {crate_id}: {} x{} ({})",
                        record.reward_name,
                        record.quantity,
                        if delivered { "delivered" } else { "stored" }
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{CRATES_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        Some("reroll") => {
            let (Some(crate_id), Some(raw_kind)) = (ctx.args.get(1), ctx.args.get(2)) else {
                return CommandResult::Usage(
                    "/crate reroll <crate_id> <virtual|physical>".to_owned(),
                );
            };
            let Some(player) = ctx.actor.player_id() else {
                let message = format!("{CRATES_PREFIX} Player-only command.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let Some(kind) = KeyKind::parse(raw_kind) else {
                let message = format!("{CRATES_PREFIX} {}", CrateError::UnknownKeyKind);
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            match service.reroll(player, crate_id, kind) {
                Ok(record) => {
                    let delivered = deliver_reward_item(server, player, &record);
                    if record.rare && service.config().broadcasts_enabled {
                        server.broadcast(&Component::text(format!(
                            "{CRATES_PREFIX} {} rerolled {} and won {} x{}!",
                            player, record.crate_id, record.reward_name, record.quantity
                        )));
                    }
                    let message = format!(
                        "{CRATES_PREFIX} Rerolled {crate_id}: {} x{} ({})",
                        record.reward_name,
                        record.quantity,
                        if delivered { "delivered" } else { "stored" }
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{CRATES_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        _ => {
            let usage = format!("{CRATES_PREFIX} Usage: /crate <preview|open|bulk|reroll>");
            sink.send_message(&usage);
            CommandResult::Usage(usage)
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

fn handle_crates_admin_command(
    service: &CratesService,
    ctx: &CommandContext<'_>,
    server: &mut dyn ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(sub) = ctx.args.first().map(String::as_str) else {
        let usage = format!(
            "{CRATES_PREFIX} Usage: /cratesadmin <reload|givekey|open|bind|unbind|setpity|status>"
        );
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
                        "{CRATES_PREFIX} Config reloaded: crates={} broadcasts={}",
                        config.crates.len(),
                        config.broadcasts_enabled
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{CRATES_PREFIX} Reload failed: {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "givekey" => {
            let (Some(raw_player), Some(raw_kind), Some(raw_amount)) =
                (ctx.args.get(1), ctx.args.get(2), ctx.args.get(3))
            else {
                return CommandResult::Usage(
                    "/cratesadmin givekey <player> <physical|virtual> <amount>".to_owned(),
                );
            };
            let Some(player) = resolve_player(server, raw_player) else {
                let message = format!("{CRATES_PREFIX} Unknown player '{raw_player}'.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let Some(kind) = KeyKind::parse(raw_kind) else {
                let message = format!("{CRATES_PREFIX} {}", CrateError::UnknownKeyKind);
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let Ok(amount) = raw_amount.parse::<u32>() else {
                let message = format!("{CRATES_PREFIX} Invalid amount.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            match service.grant_key(player, kind, amount) {
                Ok(balance) => {
                    let message = format!(
                        "{CRATES_PREFIX} Gave {amount} {raw_kind} key(s) to {raw_player} (physical={}, virtual={}).",
                        balance.physical_keys, balance.virtual_keys
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{CRATES_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "open" => {
            let (Some(raw_player), Some(crate_id), Some(raw_kind)) =
                (ctx.args.get(1), ctx.args.get(2), ctx.args.get(3))
            else {
                return CommandResult::Usage(
                    "/cratesadmin open <player> <crate_id> <physical|virtual>".to_owned(),
                );
            };
            let Some(player) = resolve_player(server, raw_player) else {
                let message = format!("{CRATES_PREFIX} Unknown player '{raw_player}'.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let Some(kind) = KeyKind::parse(raw_kind) else {
                let message = format!("{CRATES_PREFIX} {}", CrateError::UnknownKeyKind);
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            match open_and_deliver(service, server, player, crate_id, kind) {
                Ok((record, delivered)) => {
                    let message = format!(
                        "{CRATES_PREFIX} Opened {crate_id} for {raw_player}: {} x{} ({})",
                        record.reward_name,
                        record.quantity,
                        if delivered { "delivered" } else { "stored" }
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{CRATES_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "bind" => {
            let (Some(crate_id), Some(world), Some(raw_x), Some(raw_y), Some(raw_z)) = (
                ctx.args.get(1),
                ctx.args.get(2),
                ctx.args.get(3),
                ctx.args.get(4),
                ctx.args.get(5),
            ) else {
                return CommandResult::Usage(
                    "/cratesadmin bind <crate_id> <world> <x> <y> <z>".to_owned(),
                );
            };
            let (Ok(x), Ok(y), Ok(z)) = (
                raw_x.parse::<i32>(),
                raw_y.parse::<i32>(),
                raw_z.parse::<i32>(),
            ) else {
                let message = format!("{CRATES_PREFIX} Invalid block coordinates.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            match service.bind_block(world, x, y, z, crate_id) {
                Ok(()) => {
                    let message = format!(
                        "{CRATES_PREFIX} Bound block {world} {x},{y},{z} to crate {crate_id}."
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{CRATES_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "unbind" => {
            let (Some(world), Some(raw_x), Some(raw_y), Some(raw_z)) = (
                ctx.args.get(1),
                ctx.args.get(2),
                ctx.args.get(3),
                ctx.args.get(4),
            ) else {
                return CommandResult::Usage("/cratesadmin unbind <world> <x> <y> <z>".to_owned());
            };
            let (Ok(x), Ok(y), Ok(z)) = (
                raw_x.parse::<i32>(),
                raw_y.parse::<i32>(),
                raw_z.parse::<i32>(),
            ) else {
                let message = format!("{CRATES_PREFIX} Invalid block coordinates.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let removed = service.unbind_block(world, x, y, z);
            let message = format!(
                "{CRATES_PREFIX} Block {world} {x},{y},{z} {}.",
                if removed { "unbound" } else { "was not bound" }
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "setpity" => {
            let Some(raw) = ctx.args.get(1) else {
                return CommandResult::Usage("/cratesadmin setpity <threshold>".to_owned());
            };
            let Ok(threshold) = raw.parse::<u32>() else {
                let message = format!("{CRATES_PREFIX} Invalid pity threshold.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            match service.set_pity_threshold(threshold) {
                Ok(()) => {
                    let message =
                        format!("{CRATES_PREFIX} Pity threshold set to {threshold} opens.");
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{CRATES_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "status" => {
            let snapshot = service.panel_snapshot();
            let message = format!(
                "{CRATES_PREFIX} crates={} opens={} physical_issued={} virtual_issued={} broadcasts={} history={}",
                snapshot.crates,
                snapshot.total_opens,
                snapshot.physical_keys_issued,
                snapshot.virtual_keys_issued,
                snapshot.broadcasts_sent,
                snapshot.history_count
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        other => {
            let usage = format!("{CRATES_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&usage);
            CommandResult::Usage(usage)
        }
    }
}

fn register_commands(ctx: &mut PluginContext<'_>, service: Arc<CratesService>) -> SdkResult<()> {
    let crates_service = Arc::clone(&service);
    ctx.register_command(
        CommandSpec::new("crate")
            .description("Preview and open loot crates")
            .usage("/crate <preview|open|bulk|reroll>")
            .subcommand(
                CommandSpec::new("preview").arg(
                    ArgSpec::required("crate_id")
                        .with_type(sunrise_plugin_sdk::brigadier::ArgumentType::Word),
                ),
            )
            .subcommand(
                CommandSpec::new("open")
                    .arg(ArgSpec::required("crate_id"))
                    .arg(ArgSpec::required("key_kind"))
                    .arg(ArgSpec::optional("count")),
            )
            .subcommand(
                CommandSpec::new("bulk")
                    .arg(ArgSpec::required("crate_id"))
                    .arg(ArgSpec::required("key_kind"))
                    .arg(ArgSpec::required("count")),
            )
            .subcommand(
                CommandSpec::new("reroll")
                    .arg(ArgSpec::required("crate_id"))
                    .arg(ArgSpec::required("key_kind")),
            ),
        Box::new(move |command_ctx, server, sink| {
            handle_crate_command(&crates_service, command_ctx, server, sink)
        }),
    )?;
    let admin_service = Arc::clone(&service);
    ctx.register_command(
        CommandSpec::new("cratesadmin")
            .permission(ADMIN_PERMISSION)
            .description("Manage crates config, keys and openings")
            .usage("/cratesadmin <reload|givekey|open|bind|unbind|setpity|status>")
            .subcommand(CommandSpec::new("reload"))
            .subcommand(
                CommandSpec::new("givekey")
                    .arg(ArgSpec::required("player").with_type(ArgumentType::Word))
                    .arg(ArgSpec::required("key_kind").with_type(ArgumentType::Word))
                    .arg(ArgSpec::required("amount")),
            )
            .subcommand(
                CommandSpec::new("open")
                    .arg(ArgSpec::required("player").with_type(ArgumentType::Word))
                    .arg(ArgSpec::required("crate_id").with_type(ArgumentType::Word))
                    .arg(ArgSpec::required("key_kind").with_type(ArgumentType::Word)),
            )
            .subcommand(
                CommandSpec::new("bind")
                    .arg(ArgSpec::required("crate_id").with_type(ArgumentType::Word))
                    .arg(ArgSpec::required("world").with_type(ArgumentType::Word))
                    .arg(ArgSpec::required("x"))
                    .arg(ArgSpec::required("y"))
                    .arg(ArgSpec::required("z")),
            )
            .subcommand(
                CommandSpec::new("unbind")
                    .arg(ArgSpec::required("world").with_type(ArgumentType::Word))
                    .arg(ArgSpec::required("x"))
                    .arg(ArgSpec::required("y"))
                    .arg(ArgSpec::required("z")),
            )
            .subcommand(CommandSpec::new("setpity").arg(ArgSpec::required("threshold")))
            .subcommand(CommandSpec::new("status")),
        Box::new(move |command_ctx, server, sink| {
            handle_crates_admin_command(&admin_service, command_ctx, server, sink)
        }),
    )?;
    Ok(())
}

fn register_events(ctx: &mut PluginContext<'_>, service: Arc<CratesService>) {
    let interact_service = Arc::clone(&service);
    ctx.subscribe::<PlayerInteractEvent>(EventPriority::Normal, move |event, server| {
        if event.action != InteractAction::RightClickBlock {
            return;
        }
        let Some(pos) = event.clicked_block else {
            return;
        };
        let Some(crate_id) =
            interact_service.bound_crate(event.world.as_str(), pos.x, pos.y, pos.z)
        else {
            return;
        };
        let player = event.player;
        let mut sneaking = false;
        let _ = server.with_player(player, &mut |target| {
            sneaking = target.is_sneaking();
        });
        if sneaking {
            match open_and_deliver(
                &interact_service,
                server,
                player,
                &crate_id,
                KeyKind::Physical,
            ) {
                Ok((record, delivered)) => {
                    let message = format!(
                        "{CRATES_PREFIX} Opened {crate_id}: {} x{} ({})",
                        record.reward_name,
                        record.quantity,
                        if delivered { "delivered" } else { "stored" }
                    );
                    send_player_message(server, player, &message);
                }
                Err(err) => {
                    send_player_message(server, player, &format!("{CRATES_PREFIX} {err}"));
                }
            }
        } else {
            match interact_service.preview(&crate_id) {
                Ok(entries) => {
                    let lines: Vec<String> = entries
                        .iter()
                        .map(|entry| {
                            format!(
                                "{} x{} ({:.1}%)",
                                entry.name, entry.quantity, entry.chance_percent
                            )
                        })
                        .collect();
                    let message = format!("{CRATES_PREFIX} {crate_id}: {}", lines.join(", "));
                    send_player_message(server, player, &message);
                }
                Err(err) => {
                    send_player_message(server, player, &format!("{CRATES_PREFIX} {err}"));
                }
            }
        }
    });
}

impl Plugin for SunriseCratesPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let config_result = {
            let store = ctx.config();
            let loaded = load_config(&store);
            if !store.exists(CONFIG_PATH) {
                let config = CratesConfig::default();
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
                CratesConfig::default()
            }
        };
        self.service.set_data_dir(ctx.data_dir());
        if let Err(err) = self.service.load_state() {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to load state: {err}"));
        }
        if let Err(err) = self.service.apply_config(config) {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("invalid crate config: {err}"));
        }
        register_commands(ctx, Arc::clone(&self.service))?;
        register_events(ctx, Arc::clone(&self.service));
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
    use sunrise_plugin_sdk::identity::WorldId;
    use sunrise_plugin_sdk::live_host::LiveServerHost;
    use sunrise_plugin_sdk::manager::{PluginManager, PluginState};
    use sunrise_plugin_sdk::player::{MockPlayer, Player};
    use sunrise_plugin_sdk::server::Server;
    use sunrise_plugin_sdk::spatial::BlockPos;
    use sunrise_plugin_sdk::spatial::Location;

    fn ok<T, E: fmt::Display>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("unexpected error: {err}"),
        }
    }

    fn temp_data_dir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("sunrise-crates-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    fn sample_crate() -> CrateDefinition {
        CrateDefinition {
            id: "common".to_owned(),
            name: "Common Crate".to_owned(),
            entries: vec![
                LootEntry {
                    id: "bread".to_owned(),
                    name: "Bread".to_owned(),
                    weight: 70,
                    quantity: 4,
                    rare: false,
                },
                LootEntry {
                    id: "diamond".to_owned(),
                    name: "Diamond".to_owned(),
                    weight: 30,
                    quantity: 1,
                    rare: true,
                },
            ],
        }
    }

    #[test]
    fn register_crate_validation() {
        let service = CratesService::new();
        assert_eq!(
            service
                .register_crate(CrateDefinition {
                    id: "bad id!".to_owned(),
                    name: "Bad".to_owned(),
                    entries: sample_crate().entries,
                })
                .unwrap_err_ok(),
            CrateError::InvalidCrateId
        );
        assert_eq!(
            service
                .register_crate(CrateDefinition {
                    id: "empty".to_owned(),
                    name: "Empty".to_owned(),
                    entries: Vec::new(),
                })
                .unwrap_err_ok(),
            CrateError::InvalidLoot
        );
        ok(service.register_crate(sample_crate()));
        assert_eq!(
            service.register_crate(sample_crate()).unwrap_err_ok(),
            CrateError::CrateAlreadyExists
        );
        assert_eq!(
            service.preview("missing").unwrap_err_ok(),
            CrateError::UnknownCrate
        );
    }

    #[test]
    fn preview_chances_and_weighted_rolls() {
        let service = CratesService::new();
        ok(service.register_crate(sample_crate()));
        let preview = ok(service.preview("common"));
        assert_eq!(preview.len(), 2);
        let total: f64 = preview.iter().map(|entry| entry.chance_percent).sum();
        assert!((total - 100.0).abs() < 1e-9);
        assert!((preview[0].chance_percent - 70.0).abs() < 1e-9);

        let player = PlayerId::new(5);
        ok(service.grant_key(player, KeyKind::Virtual, 2_000));
        let mut rares = 0;
        for seed in 0..1_000u64 {
            let record = ok(service.open_with_seed(player, "common", KeyKind::Virtual, seed));
            if record.rare {
                rares += 1;
            }
        }
        assert!(
            (200..=400).contains(&rares),
            "rare count out of range: {rares}"
        );
        assert_eq!(service.key_balance(player).virtual_keys, 1_000);
        assert_eq!(service.history(5).len(), 5);
    }

    #[test]
    fn keys_consumption_and_history_cap() {
        let service = CratesService::new();
        ok(service.register_crate(sample_crate()));
        let player = PlayerId::new(11);
        assert_eq!(
            service
                .open_with_seed(player, "common", KeyKind::Physical, 1)
                .unwrap_err_ok(),
            CrateError::NoKey
        );
        assert_eq!(
            service
                .grant_key(player, KeyKind::Physical, 0)
                .unwrap_err_ok(),
            CrateError::InvalidAmount
        );
        ok(service.grant_key(player, KeyKind::Physical, MAX_HISTORY as u32 + 5));
        for seed in 0..MAX_HISTORY {
            ok(service.open_with_seed(player, "common", KeyKind::Physical, seed as u64));
        }
        assert_eq!(service.history(MAX_HISTORY + 10).len(), MAX_HISTORY);
        assert_eq!(
            service.key_balance(player),
            KeyBalance {
                physical_keys: 5,
                virtual_keys: 0
            }
        );
        for seed in 0..5 {
            ok(service.open_with_seed(player, "common", KeyKind::Physical, seed));
        }
        assert_eq!(
            service
                .open_with_seed(player, "common", KeyKind::Physical, 1)
                .unwrap_err_ok(),
            CrateError::NoKey
        );
    }

    #[test]
    fn broadcasts_and_snapshot() {
        let service = CratesService::new();
        ok(service.register_crate(sample_crate()));
        let player = PlayerId::new(1);
        ok(service.grant_key(player, KeyKind::Virtual, 10));
        for seed in 0..10u64 {
            ok(service.open_with_seed(player, "common", KeyKind::Virtual, seed));
        }
        let snapshot = service.panel_snapshot();
        assert_eq!(snapshot.plugin, PLUGIN_NAME);
        assert_eq!(snapshot.crates, 1);
        assert_eq!(snapshot.total_opens, 10);
        assert_eq!(snapshot.virtual_keys_issued, 10);
        assert_eq!(
            snapshot.broadcasts_sent,
            service.history(100).iter().filter(|r| r.rare).count() as u64
        );
        let value: serde_json::Value = ok(serde_json::from_str(&service.panel_snapshot_json()));
        assert_eq!(value["plugin"], PLUGIN_NAME);
        let _ = format!("{:?}", service.panel_descriptor());
    }

    #[test]
    fn config_round_trip_and_secure_open() {
        let store = MemoryConfigStore::new();
        let config = CratesConfig {
            crates: vec![sample_crate()],
            broadcasts_enabled: false,
            ..CratesConfig::default()
        };
        ok(save_config(&store, &config));
        assert_eq!(ok(load_config(&store)), config);
        let service = CratesService::new();
        ok(service.apply_config(config));
        let player = PlayerId::new(2);
        ok(service.grant_key(player, KeyKind::Virtual, 4));
        for _ in 0..4 {
            let record = ok(service.open(player, "common", KeyKind::Virtual));
            assert!(record.reward_id == "bread" || record.reward_id == "diamond");
        }
        assert_eq!(service.panel_snapshot().total_opens, 4);
        assert_eq!(service.panel_snapshot().broadcasts_sent, 0);
        assert_eq!(
            service
                .open(player, "common", KeyKind::Virtual)
                .unwrap_err_ok(),
            CrateError::NoKey
        );
    }

    #[test]
    fn item_delivery_adds_reward_to_inventory() {
        let mut host = LiveServerHost::new();
        let world = ok(WorldId::new("overworld"));
        let player = PlayerId::new(3);
        host.server_mut().add_player(MockPlayer::new(
            player,
            "Alice",
            Location::at(world, 0.0, 64.0, 0.0),
        ));
        let record = OpenRecord {
            player,
            crate_id: "common".to_owned(),
            key_kind: KeyKind::Virtual,
            reward_id: "bread".to_owned(),
            reward_name: "Bread".to_owned(),
            quantity: 4,
            rare: false,
            rerolled: false,
        };
        assert!(deliver_reward_item(&mut host, player, &record));
        let count = host
            .server()
            .mock_player(player)
            .map(|p| {
                p.inventory()
                    .get_contents()
                    .iter()
                    .flatten()
                    .filter(|item| item.material == MaterialId::vanilla("bread"))
                    .map(|item| u32::from(item.amount))
                    .sum::<u32>()
            })
            .unwrap_or(0);
        assert_eq!(count, 4);
    }

    #[test]
    fn crash_restart_restores_crates_keys_history() {
        let dir =
            std::env::temp_dir().join(format!("sunrise-crates-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ok(std::fs::create_dir_all(&dir));
        let service = CratesService::new();
        service.set_data_dir(dir.clone());
        ok(service.register_crate(sample_crate()));
        let player = PlayerId::new(9);
        ok(service.grant_key(player, KeyKind::Physical, 3));
        ok(service.open_with_seed(player, "common", KeyKind::Physical, 7));
        ok(service.persist_state());

        let restarted = CratesService::new();
        restarted.set_data_dir(dir.clone());
        assert!(ok(restarted.load_state()));
        assert_eq!(restarted.panel_snapshot().crates, 1);
        assert_eq!(restarted.key_balance(player).physical_keys, 2);
        assert_eq!(restarted.history(10).len(), 1);
        assert_eq!(restarted.panel_snapshot().total_opens, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pity_forces_rare_at_threshold() {
        let service = CratesService::new();
        ok(service.register_crate(sample_crate()));
        ok(service.set_pity_threshold(3));
        let player = PlayerId::new(41);
        ok(service.grant_key(player, KeyKind::Virtual, 10));
        // Seeds 0,1,2 all roll below the 70% bread weight with this table; the third must be forced rare.
        let mut saw_forced = false;
        for seed in 0..3u64 {
            let record = ok(service.open_with_seed(player, "common", KeyKind::Virtual, seed));
            if record.rare {
                saw_forced = true;
            }
        }
        assert!(saw_forced);
        assert_eq!(service.pity_counter(player, "common"), 0);
        assert_eq!(service.panel_snapshot().pity_triggers, 1);
        ok(service.set_pity_threshold(0));
        assert_eq!(service.pity_counter(player, "common"), 0);
    }

    #[test]
    fn bulk_open_and_reroll() {
        let service = CratesService::new();
        ok(service.register_crate(sample_crate()));
        let player = PlayerId::new(42);
        ok(service.grant_key(player, KeyKind::Virtual, 10));
        let records =
            ok(service.open_bulk_with_seeds(player, "common", KeyKind::Virtual, &[1, 2, 3, 4]));
        assert_eq!(records.len(), 4);
        assert_eq!(service.key_balance(player).virtual_keys, 6);
        assert_eq!(service.panel_snapshot().bulk_opens, 4);
        assert_eq!(
            service
                .open_bulk_with_seeds(player, "common", KeyKind::Virtual, &[0; 20])
                .unwrap_err_ok(),
            CrateError::BulkTooLarge
        );
        let reroll = ok(service.reroll_with_seed(player, "common", KeyKind::Virtual, 9));
        assert!(reroll.rerolled);
        assert_eq!(service.key_balance(player).virtual_keys, 5);
        assert_eq!(service.panel_snapshot().rerolls, 1);
        let stranger = PlayerId::new(43);
        ok(service.grant_key(stranger, KeyKind::Virtual, 1));
        assert_eq!(
            service
                .reroll_with_seed(stranger, "common", KeyKind::Virtual, 9)
                .unwrap_err_ok(),
            CrateError::NoRerollTarget
        );
    }

    #[test]
    fn block_binding_and_interact_preview_open() {
        let dir = temp_data_dir("binding");
        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        let world = ok(WorldId::new("overworld"));
        ok(host.server_mut().create_world(&world));
        let player = PlayerId::new(44);
        host.server_mut().add_player(MockPlayer::new(
            player,
            "Alice",
            Location::at(world.clone(), 0.0, 64.0, 0.0),
        ));
        let mut manager = PluginManager::new();
        let plugin = SunriseCratesPlugin::new();
        let service = plugin.service();
        assert!(manager.register(Box::new(plugin)).is_ok());
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        ok(service.bind_block("overworld", 2, 64, 3, "common"));
        assert_eq!(
            service.bound_crate("overworld", 2, 64, 3).as_deref(),
            Some("common")
        );
        ok(service.grant_key(player, KeyKind::Physical, 1));
        let mut interact = PlayerInteractEvent {
            player,
            world: world.clone(),
            action: InteractAction::RightClickBlock,
            hand: sunrise_plugin_sdk::entity::EquipmentSlot::Hand,
            clicked_block: Some(BlockPos::new(2, 64, 3)),
            block_face: None,
            item: None,
            use_interacted_block: sunrise_plugin_sdk::events::player::EventResult::Default,
            use_item_in_hand: sunrise_plugin_sdk::events::player::EventResult::Default,
        };
        ok(dispatch_event(&mut host, &mut interact));
        let sent = host
            .server()
            .mock_player(player)
            .map(|p| p.sent_components().len())
            .unwrap_or(0);
        assert!(sent >= 1);
        assert!(host.server_mut().with_player(player, &mut |p| {
            p.set_sneaking(true);
        }));
        ok(dispatch_event(&mut host, &mut interact));
        assert_eq!(service.key_balance(player).physical_keys, 0);
        assert_eq!(service.panel_snapshot().total_opens, 1);
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_restart_restores_pity_bindings_and_counters() {
        let dir = temp_data_dir("restart_pity");
        let service = CratesService::new();
        service.set_data_dir(dir.clone());
        ok(service.register_crate(sample_crate()));
        ok(service.bind_block("overworld", 1, 2, 3, "common"));
        let player = PlayerId::new(45);
        ok(service.grant_key(player, KeyKind::Virtual, 5));
        ok(service.open_with_seed(player, "common", KeyKind::Virtual, 0));
        ok(service.persist_state());
        let restarted = CratesService::new();
        restarted.set_data_dir(dir.clone());
        assert!(ok(restarted.load_state()));
        assert_eq!(
            restarted.bound_crate("overworld", 1, 2, 3).as_deref(),
            Some("common")
        );
        assert_eq!(restarted.pity_counter(player, "common"), 1);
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
                .register(Box::new(SunriseCratesPlugin::new()))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
