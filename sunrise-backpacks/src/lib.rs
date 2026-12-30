#![forbid(unsafe_code)]
//! `sunrise-backpacks`: persistent permission-sized backpacks with item storage and slots.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::error::SdkResult;
use sunrise_plugin_sdk::event::EventPriority;
use sunrise_plugin_sdk::events::player::PlayerJoinEvent;
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::inventory::Inventory;
use sunrise_plugin_sdk::item::{ItemStack as SdkItemStack, MaterialId};
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext, ServerContext};

mod storage;
use crate::storage::{atomic_write, confined_read_path, confined_write_path};

pub const PLUGIN_NAME: &str = "sunrise-backpacks";
pub const ADMIN_PERMISSION: &str = "sunrise.backpacks.admin";
pub const STATE_FILE: &str = "backpacks-state.json";
const STATE_VERSION: u32 = 1;
pub const BACKPACKS_PREFIX: &str = "[Backpacks]";
pub const DEFAULT_TIER: &str = "default";
pub const MIN_SLOTS: usize = 9;
pub const MAX_SLOTS: usize = 54;
pub const SLOT_STEP: usize = 9;
pub const MAX_STACK: u32 = 64;
pub const MAX_ITEM_LEN: usize = 64;
pub const MAX_QUANTITY: u32 = 100_000;
pub const MAX_TIER_LEN: usize = 32;
pub const MAX_PERMISSION_LEN: usize = 128;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemStack {
    pub id: String,
    pub quantity: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BackpackView {
    pub owner: PlayerId,
    pub tier: String,
    pub capacity: usize,
    pub used_slots: usize,
    pub items: Vec<ItemStack>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedSlot {
    slot: usize,
    item: ItemStack,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedBackpack {
    owner: u128,
    tier: String,
    capacity: usize,
    slots: Vec<PersistedSlot>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    tiers: BTreeMap<String, usize>,
    #[serde(default)]
    permission_tiers: BTreeMap<String, String>,
    #[serde(default)]
    player_tiers: BTreeMap<PlayerId, String>,
    #[serde(default)]
    backpacks: Vec<PersistedBackpack>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackpackError {
    InvalidTier,
    InvalidCapacity,
    InvalidPermission,
    UnknownTier,
    InvalidItem,
    InvalidQuantity,
    Full,
    NotEnough,
    TooFullToShrink,
    InvalidPersistence,
}

impl fmt::Display for BackpackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTier => f.write_str("tier names must be 1-32 alphanumeric, '_' or '-'"),
            Self::InvalidCapacity => f.write_str("capacity must be 9-54 slots in multiples of 9"),
            Self::InvalidPermission => f.write_str("permission node must be 1-128 characters"),
            Self::UnknownTier => f.write_str("tier was not found"),
            Self::InvalidItem => f.write_str("item name must be 1-64 printable characters"),
            Self::InvalidQuantity => f.write_str("quantity must be between 1 and 100000"),
            Self::Full => f.write_str("backpack does not have enough free space"),
            Self::NotEnough => f.write_str("backpack does not contain enough of that item"),
            Self::TooFullToShrink => f.write_str("cannot shrink a backpack below its used slots"),
            Self::InvalidPersistence => f.write_str("backpack persistence payload is invalid"),
        }
    }
}

impl std::error::Error for BackpackError {}

fn valid_tier(tier: &str) -> bool {
    !tier.is_empty()
        && tier.len() <= MAX_TIER_LEN
        && tier
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn valid_slots(slots: usize) -> bool {
    (MIN_SLOTS..=MAX_SLOTS).contains(&slots) && slots.is_multiple_of(SLOT_STEP)
}

fn valid_item(item: &str) -> bool {
    let trimmed = item.trim();
    !trimmed.is_empty() && trimmed.len() <= MAX_ITEM_LEN && !trimmed.chars().any(char::is_control)
}

fn default_tiers() -> BTreeMap<String, usize> {
    let mut tiers = BTreeMap::new();
    tiers.insert(DEFAULT_TIER.to_owned(), 9);
    tiers.insert("vip".to_owned(), 18);
    tiers.insert("premium".to_owned(), 27);
    tiers.insert("elite".to_owned(), 36);
    tiers.insert("legend".to_owned(), 54);
    tiers
}

#[derive(Clone)]
struct Backpack {
    tier: String,
    capacity: usize,
    slots: Vec<Option<ItemStack>>,
}

impl Backpack {
    fn new(tier: String, capacity: usize) -> Self {
        Self {
            tier,
            capacity,
            slots: vec![None; capacity],
        }
    }

    fn used_slots(&self) -> usize {
        self.slots.iter().filter(|slot| slot.is_some()).count()
    }

    fn view(&self, owner: PlayerId) -> BackpackView {
        let items = self
            .slots
            .iter()
            .filter_map(Clone::clone)
            .collect::<Vec<_>>();
        BackpackView {
            owner,
            tier: self.tier.clone(),
            capacity: self.capacity,
            used_slots: items.len(),
            items,
        }
    }
}

struct BackpackState {
    tiers: BTreeMap<String, usize>,
    permission_tiers: BTreeMap<String, String>,
    player_tiers: BTreeMap<PlayerId, String>,
    backpacks: BTreeMap<PlayerId, Backpack>,
    revision: u64,
}

pub struct BackpackService {
    state: Mutex<BackpackState>,
    data_dir: Mutex<Option<PathBuf>>,
    write_lock: Arc<Mutex<()>>,
    last_written_revision: Arc<Mutex<u64>>,
}

impl BackpackService {
    #[must_use]
    pub fn new() -> Self {
        let mut permission_tiers = BTreeMap::new();
        permission_tiers.insert("sunrise.backpacks.vip".to_owned(), "vip".to_owned());
        permission_tiers.insert("sunrise.backpacks.premium".to_owned(), "premium".to_owned());
        permission_tiers.insert("sunrise.backpacks.elite".to_owned(), "elite".to_owned());
        permission_tiers.insert("sunrise.backpacks.legend".to_owned(), "legend".to_owned());
        Self {
            state: Mutex::new(BackpackState {
                tiers: default_tiers(),
                permission_tiers,
                player_tiers: BTreeMap::new(),
                backpacks: BTreeMap::new(),
                revision: 0,
            }),
            data_dir: Mutex::new(None),
            write_lock: Arc::new(Mutex::new(())),
            last_written_revision: Arc::new(Mutex::new(0)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, BackpackState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set_data_dir(&self, dir: PathBuf) {
        *self.data_dir.lock().unwrap_or_else(PoisonError::into_inner) = Some(dir);
    }

    fn persist_entries_locked(state: &BackpackState) -> Vec<PersistedBackpack> {
        let mut entries = Vec::new();
        for (owner, backpack) in &state.backpacks {
            let slots = backpack
                .slots
                .iter()
                .enumerate()
                .filter_map(|(slot, stack)| {
                    stack.as_ref().map(|item| PersistedSlot {
                        slot,
                        item: item.clone(),
                    })
                })
                .collect();
            entries.push(PersistedBackpack {
                owner: owner.0,
                tier: backpack.tier.clone(),
                capacity: backpack.capacity,
                slots,
            });
        }
        entries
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
            tiers: state.tiers.clone(),
            permission_tiers: state.permission_tiers.clone(),
            player_tiers: state.player_tiers.clone(),
            backpacks: Self::persist_entries_locked(&state),
        };
        Some((dir, state.revision, stored))
    }

    pub fn load_state(&self) -> Result<bool, String> {
        let Some(dir) = self
            .data_dir
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        else {
            return Ok(false);
        };
        let path = confined_read_path(&dir, Path::new(STATE_FILE)).map_err(|e| e.to_string())?;
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err.to_string()),
        };
        let stored: StoredState =
            serde_json::from_slice(&bytes).map_err(|err| format!("invalid state: {err}"))?;
        let mut state = self.lock();
        if !stored.tiers.is_empty() {
            if stored
                .tiers
                .iter()
                .any(|(tier, slots)| !valid_tier(tier) || !valid_slots(*slots))
            {
                return Err("invalid tier configuration in state".to_owned());
            }
            state.tiers = stored.tiers;
        }
        if !stored.permission_tiers.is_empty() {
            state.permission_tiers = stored.permission_tiers;
        }
        state.player_tiers = stored.player_tiers;
        let mut restored = BTreeMap::new();
        for entry in stored.backpacks {
            let Some(&tier_capacity) = state.tiers.get(&entry.tier) else {
                return Err("backpack references unknown tier".to_owned());
            };
            if entry.capacity != tier_capacity || !valid_slots(entry.capacity) {
                return Err("backpack capacity does not match tier".to_owned());
            }
            let owner = PlayerId::new(entry.owner);
            if restored.contains_key(&owner) {
                return Err("duplicate backpack owner in state".to_owned());
            }
            let mut slots = vec![None; entry.capacity];
            for persisted in entry.slots {
                if persisted.slot >= entry.capacity
                    || !valid_item(&persisted.item.id)
                    || persisted.item.quantity == 0
                    || persisted.item.quantity > MAX_STACK
                    || slots[persisted.slot].is_some()
                {
                    return Err("invalid backpack slot in state".to_owned());
                }
                slots[persisted.slot] = Some(ItemStack {
                    id: persisted.item.id.trim().to_owned(),
                    quantity: persisted.item.quantity,
                });
            }
            restored.insert(
                owner,
                Backpack {
                    tier: entry.tier,
                    capacity: entry.capacity,
                    slots,
                },
            );
        }
        state.backpacks = restored;
        state.revision = state.revision.saturating_add(1);
        Ok(true)
    }

    pub fn persist_state(&self) -> Result<(), String> {
        let Some((dir, revision, stored)) = self.state_snapshot() else {
            return Ok(());
        };
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let bytes = serde_json::to_vec(&stored).map_err(|err| err.to_string())?;
        let path = confined_write_path(&dir, Path::new(STATE_FILE)).map_err(|e| e.to_string())?;
        atomic_write(&path, &bytes).map_err(|e| e.to_string())?;
        *self
            .last_written_revision
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = revision;
        Ok(())
    }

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

    #[must_use]
    pub fn permission_nodes(&self) -> Vec<String> {
        self.lock().permission_tiers.keys().cloned().collect()
    }

    #[must_use]
    pub fn tier_capacity(&self, tier: &str) -> Option<usize> {
        self.lock().tiers.get(tier).copied()
    }

    pub fn set_tier_capacity(&self, tier: &str, slots: usize) -> Result<(), BackpackError> {
        if !valid_tier(tier) {
            return Err(BackpackError::InvalidTier);
        }
        if !valid_slots(slots) {
            return Err(BackpackError::InvalidCapacity);
        }
        let mut state = self.lock();
        let shrinking = state
            .backpacks
            .values()
            .filter(|backpack| backpack.tier == tier)
            .any(|backpack| backpack.used_slots() > slots);
        if shrinking {
            return Err(BackpackError::TooFullToShrink);
        }
        state.tiers.insert(tier.to_owned(), slots);
        for backpack in state
            .backpacks
            .values_mut()
            .filter(|backpack| backpack.tier == tier)
        {
            backpack.capacity = slots;
            backpack.slots.resize(slots, None);
        }
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(())
    }

    pub fn set_permission_tier(&self, permission: &str, tier: &str) -> Result<(), BackpackError> {
        if permission.trim().is_empty()
            || permission.len() > MAX_PERMISSION_LEN
            || permission.chars().any(char::is_control)
        {
            return Err(BackpackError::InvalidPermission);
        }
        let mut state = self.lock();
        if !state.tiers.contains_key(tier) {
            return Err(BackpackError::UnknownTier);
        }
        state
            .permission_tiers
            .insert(permission.trim().to_owned(), tier.to_owned());
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(())
    }

    fn set_player_tier_locked(
        state: &mut BackpackState,
        player: PlayerId,
        tier: &str,
    ) -> Result<usize, BackpackError> {
        let Some(&capacity) = state.tiers.get(tier) else {
            return Err(BackpackError::UnknownTier);
        };
        if state
            .backpacks
            .get(&player)
            .is_some_and(|backpack| backpack.used_slots() > capacity)
        {
            return Err(BackpackError::TooFullToShrink);
        }
        if let Some(backpack) = state.backpacks.get_mut(&player) {
            backpack.tier = tier.to_owned();
            backpack.capacity = capacity;
            backpack.slots.resize(capacity, None);
        }
        state.player_tiers.insert(player, tier.to_owned());
        state.revision = state.revision.saturating_add(1);
        Ok(capacity)
    }

    pub fn set_player_tier(&self, player: PlayerId, tier: &str) -> Result<usize, BackpackError> {
        let mut state = self.lock();
        let result = Self::set_player_tier_locked(&mut state, player, tier);
        drop(state);
        if result.is_ok() {
            self.persist_state_async();
        }
        result
    }

    /// Selects the largest tier matched by the player's permission nodes.
    pub fn assign_by_permissions(
        &self,
        player: PlayerId,
        permissions: &[&str],
    ) -> Result<usize, BackpackError> {
        let mut state = self.lock();
        let mut selected = DEFAULT_TIER.to_owned();
        let mut best_capacity = state.tiers.get(DEFAULT_TIER).copied().unwrap_or(MIN_SLOTS);
        for permission in permissions {
            let Some(tier) = state.permission_tiers.get(*permission) else {
                continue;
            };
            let Some(&capacity) = state.tiers.get(tier) else {
                continue;
            };
            if capacity > best_capacity {
                best_capacity = capacity;
                selected = tier.clone();
            }
        }
        let result = Self::set_player_tier_locked(&mut state, player, &selected);
        drop(state);
        if result.is_ok() {
            self.persist_state_async();
        }
        result
    }

    fn ensure_backpack(state: &mut BackpackState, player: PlayerId) -> Backpack {
        if let Some(backpack) = state.backpacks.get(&player) {
            return backpack.clone();
        }
        let tier = state
            .player_tiers
            .get(&player)
            .cloned()
            .unwrap_or_else(|| DEFAULT_TIER.to_owned());
        let capacity = state.tiers.get(&tier).copied().unwrap_or(MIN_SLOTS);
        Backpack::new(tier, capacity)
    }

    pub fn add_item(
        &self,
        player: PlayerId,
        item_id: &str,
        quantity: u32,
    ) -> Result<BackpackView, BackpackError> {
        if !valid_item(item_id) {
            return Err(BackpackError::InvalidItem);
        }
        if quantity == 0 || quantity > MAX_QUANTITY {
            return Err(BackpackError::InvalidQuantity);
        }
        let trimmed = item_id.trim();
        let mut state = self.lock();
        let mut backpack = Self::ensure_backpack(&mut state, player);
        let mut slots = backpack.slots.clone();
        let mut remaining = quantity;

        for slot in &mut slots {
            if remaining == 0 {
                break;
            }
            if let Some(stack) = slot.as_mut()
                && stack.id == trimmed
                && stack.quantity < MAX_STACK
            {
                let room = MAX_STACK - stack.quantity;
                let moved = remaining.min(room);
                stack.quantity += moved;
                remaining -= moved;
            }
        }
        for slot in &mut slots {
            if remaining == 0 {
                break;
            }
            if slot.is_none() {
                let moved = remaining.min(MAX_STACK);
                *slot = Some(ItemStack {
                    id: trimmed.to_owned(),
                    quantity: moved,
                });
                remaining -= moved;
            }
        }
        if remaining > 0 {
            return Err(BackpackError::Full);
        }
        backpack.slots = slots;
        let view = backpack.view(player);
        state.backpacks.insert(player, backpack);
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    pub fn remove_item(
        &self,
        player: PlayerId,
        item_id: &str,
        quantity: u32,
    ) -> Result<BackpackView, BackpackError> {
        if !valid_item(item_id) {
            return Err(BackpackError::InvalidItem);
        }
        if quantity == 0 || quantity > MAX_QUANTITY {
            return Err(BackpackError::InvalidQuantity);
        }
        let trimmed = item_id.trim();
        let mut state = self.lock();
        let Some(mut backpack) = state.backpacks.get(&player).cloned() else {
            return Err(BackpackError::NotEnough);
        };
        let available: u64 = backpack
            .slots
            .iter()
            .flatten()
            .filter(|stack| stack.id == trimmed)
            .map(|stack| u64::from(stack.quantity))
            .sum();
        if available < u64::from(quantity) {
            return Err(BackpackError::NotEnough);
        }
        let mut remaining = quantity;
        for slot in &mut backpack.slots {
            if remaining == 0 {
                break;
            }
            let mut empty = false;
            if let Some(stack) = slot.as_mut()
                && stack.id == trimmed
            {
                let taken = remaining.min(stack.quantity);
                stack.quantity -= taken;
                remaining -= taken;
                if stack.quantity == 0 {
                    empty = true;
                }
            }
            if empty {
                *slot = None;
            }
        }
        let view = backpack.view(player);
        state.backpacks.insert(player, backpack);
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    pub fn clear_backpack(&self, player: PlayerId) -> Result<BackpackView, BackpackError> {
        let mut state = self.lock();
        if let Some(backpack) = state.backpacks.get_mut(&player) {
            backpack.slots.fill(None);
            let view = backpack.view(player);
            state.revision = state.revision.saturating_add(1);
            drop(state);
            self.persist_state_async();
            return Ok(view);
        }
        let fallback = Self::ensure_backpack(&mut state, player);
        Ok(fallback.view(player))
    }

    pub fn open(&self, player: PlayerId) -> BackpackView {
        let mut state = self.lock();
        if !state.backpacks.contains_key(&player) {
            let backpack = Self::ensure_backpack(&mut state, player);
            state.backpacks.insert(player, backpack);
        }
        match state.backpacks.get(&player) {
            Some(backpack) => backpack.view(player),
            None => Backpack::new(DEFAULT_TIER.to_owned(), MIN_SLOTS).view(player),
        }
    }

    pub fn export_json(&self) -> String {
        let state = self.lock();
        let mut entries = Vec::new();
        for (owner, backpack) in &state.backpacks {
            let slots = backpack
                .slots
                .iter()
                .enumerate()
                .filter_map(|(slot, stack)| {
                    stack.as_ref().map(|item| PersistedSlot {
                        slot,
                        item: item.clone(),
                    })
                })
                .collect();
            entries.push(PersistedBackpack {
                owner: owner.0,
                tier: backpack.tier.clone(),
                capacity: backpack.capacity,
                slots,
            });
        }
        serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_owned())
    }

    pub fn import_json(&self, raw: &str) -> Result<usize, BackpackError> {
        let entries: Vec<PersistedBackpack> =
            serde_json::from_str(raw).map_err(|_| BackpackError::InvalidPersistence)?;
        let mut state = self.lock();
        let mut restored = BTreeMap::new();
        for entry in entries {
            let Some(&tier_capacity) = state.tiers.get(&entry.tier) else {
                return Err(BackpackError::InvalidPersistence);
            };
            if entry.capacity != tier_capacity || !valid_slots(entry.capacity) {
                return Err(BackpackError::InvalidPersistence);
            }
            let owner = PlayerId::new(entry.owner);
            if restored.contains_key(&owner) {
                return Err(BackpackError::InvalidPersistence);
            }
            let mut slots = vec![None; entry.capacity];
            for persisted in entry.slots {
                if persisted.slot >= entry.capacity
                    || !valid_item(&persisted.item.id)
                    || persisted.item.quantity == 0
                    || persisted.item.quantity > MAX_STACK
                    || slots[persisted.slot].is_some()
                {
                    return Err(BackpackError::InvalidPersistence);
                }
                slots[persisted.slot] = Some(ItemStack {
                    id: persisted.item.id.trim().to_owned(),
                    quantity: persisted.item.quantity,
                });
            }
            restored.insert(
                owner,
                Backpack {
                    tier: entry.tier,
                    capacity: entry.capacity,
                    slots,
                },
            );
        }
        let count = restored.len();
        state.backpacks = restored;
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(count)
    }

    #[must_use]
    pub fn panel_snapshot(&self) -> BackpackPanelSnapshot {
        let state = self.lock();
        let total_slots: usize = state.backpacks.values().map(|bp| bp.capacity).sum();
        let used_slots: usize = state.backpacks.values().map(Backpack::used_slots).sum();
        let stored_items: u64 = state
            .backpacks
            .values()
            .flat_map(|bp| bp.slots.iter().flatten())
            .map(|stack| u64::from(stack.quantity))
            .sum();
        BackpackPanelSnapshot {
            plugin: PLUGIN_NAME.to_owned(),
            backpacks: state.backpacks.len(),
            total_slots,
            used_slots,
            stored_items,
            tiers: state.tiers.len(),
            permission_bindings: state.permission_tiers.len(),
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
        let lines: Vec<String> = self
            .lock()
            .tiers
            .iter()
            .map(|(tier, slots)| format!("{tier}: {slots} slots"))
            .collect();
        PanelDescriptor::new(PLUGIN_NAME, Component::text("Sunrise Backpacks"))
            .with_revision(snapshot.revision)
            .with_widgets(vec![
                PanelWidget::metric("backpacks", snapshot.backpacks as f64),
                PanelWidget::metric("total_slots", snapshot.total_slots as f64),
                PanelWidget::metric("used_slots", snapshot.used_slots as f64),
                PanelWidget::metric("stored_items", snapshot.stored_items as f64),
                PanelWidget::log(lines),
            ])
    }
}

impl Default for BackpackService {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct BackpackPanelSnapshot {
    pub plugin: String,
    pub backpacks: usize,
    pub total_slots: usize,
    pub used_slots: usize,
    pub stored_items: u64,
    pub tiers: usize,
    pub permission_bindings: usize,
    pub revision: u64,
}

pub fn plugin_meta() -> PluginMeta {
    PluginMeta::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION")).with_api_version(ApiVersion::new(8, 0))
}

pub struct SunriseBackpacksPlugin {
    meta: PluginMeta,
    service: Arc<BackpackService>,
}

impl SunriseBackpacksPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self::with_service(Arc::new(BackpackService::new()))
    }

    #[must_use]
    pub fn with_service(service: Arc<BackpackService>) -> Self {
        Self {
            meta: plugin_meta(),
            service,
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<BackpackService> {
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

impl Default for SunriseBackpacksPlugin {
    fn default() -> Self {
        Self::new()
    }
}

fn material_for(item: &str) -> Option<MaterialId> {
    MaterialId::parse(item)
        .or_else(|_| MaterialId::minecraft(item))
        .ok()
}

fn inventory_has(inv: &Inventory, material: &MaterialId, quantity: u32) -> bool {
    let mut probe = inv.clone();
    probe.remove_item(material, quantity) == quantity
}

fn can_fit(inv: &Inventory, items: &[ItemStack]) -> bool {
    let mut probe = inv.clone();
    for item in items {
        let Some(material) = material_for(&item.id) else {
            return false;
        };
        let mut remaining = item.quantity;
        while remaining > 0 {
            let chunk = remaining.min(MAX_STACK);
            let Ok(stack) = SdkItemStack::new(material.clone(), u8::try_from(chunk).unwrap_or(64))
            else {
                return false;
            };
            if probe.add_item(stack, 64).is_some() {
                return false;
            }
            remaining -= chunk;
        }
    }
    true
}

fn deliver_items(server: &mut dyn ServerContext, player: PlayerId, items: &[ItemStack]) -> bool {
    let mut delivered = false;
    server.with_player(player, &mut |target| {
        let mut all_fit = true;
        for item in items {
            let Some(material) = material_for(&item.id) else {
                all_fit = false;
                break;
            };
            let mut remaining = item.quantity;
            while remaining > 0 {
                let chunk = remaining.min(MAX_STACK);
                let Ok(stack) =
                    SdkItemStack::new(material.clone(), u8::try_from(chunk).unwrap_or(64))
                else {
                    all_fit = false;
                    break;
                };
                let leftover = target.inventory_mut().add_item(stack, 64);
                let moved =
                    leftover.map_or(chunk, |left| chunk.saturating_sub(u32::from(left.amount)));
                remaining = remaining.saturating_sub(moved);
                if remaining > 0 {
                    all_fit = false;
                    break;
                }
            }
            if !all_fit {
                break;
            }
        }
        delivered = all_fit;
    });
    delivered
}

fn add_to_inventory(
    server: &mut dyn ServerContext,
    player: PlayerId,
    material: &MaterialId,
    quantity: u32,
) -> bool {
    let mut added = false;
    server.with_player(player, &mut |target| {
        let mut remaining = quantity;
        while remaining > 0 {
            let chunk = remaining.min(MAX_STACK);
            let Ok(stack) = SdkItemStack::new(material.clone(), u8::try_from(chunk).unwrap_or(64))
            else {
                break;
            };
            let leftover = target.inventory_mut().add_item(stack, 64);
            let moved = leftover.map_or(chunk, |left| chunk.saturating_sub(u32::from(left.amount)));
            remaining = remaining.saturating_sub(moved);
            if remaining > 0 {
                break;
            }
        }
        added = remaining == 0;
    });
    added
}

fn handle_backpacks_command(
    service: &BackpackService,
    ctx: &CommandContext<'_>,
    server: &mut dyn ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(player) = ctx.actor.player_id() else {
        let message = format!("{BACKPACKS_PREFIX} Player-only command.");
        sink.send_message(&message);
        return CommandResult::Error(message);
    };
    let result = match ctx.args.first().map(String::as_str) {
        None | Some("view") => {
            let view = service.open(player);
            let items: Vec<String> = view
                .items
                .iter()
                .map(|stack| format!("{} x{}", stack.id, stack.quantity))
                .collect();
            let contents = if items.is_empty() {
                "empty".to_owned()
            } else {
                items.join(", ")
            };
            Ok(format!(
                "{BACKPACKS_PREFIX} {} ({}/{} slots): {}",
                view.tier, view.used_slots, view.capacity, contents
            ))
        }
        Some("add") => {
            let item = ctx.args.get(1).map(String::as_str);
            let quantity = ctx.args.get(2).and_then(|raw| raw.parse::<u32>().ok());
            match (item, quantity) {
                (Some(item), Some(quantity)) => {
                    let Some(material) = material_for(item) else {
                        return reply_backpacks(sink, Err(BackpackError::InvalidItem));
                    };
                    let mut has = false;
                    let online = server.with_player(player, &mut |target| {
                        has = inventory_has(target.inventory(), &material, quantity);
                    });
                    if !online || !has {
                        return reply_backpacks(sink, Err(BackpackError::NotEnough));
                    }
                    server.with_player(player, &mut |target| {
                        let _ = target.inventory_mut().remove_item(&material, quantity);
                    });
                    match service.add_item(player, item, quantity) {
                        Ok(view) => Ok(format!(
                            "{BACKPACKS_PREFIX} Stored {} x{}. Used {}/{} slots.",
                            item, quantity, view.used_slots, view.capacity
                        )),
                        Err(err) => {
                            let _ = add_to_inventory(server, player, &material, quantity);
                            Err(err)
                        }
                    }
                }
                _ => return CommandResult::Usage("/bp add <item> <qty>".to_owned()),
            }
        }
        Some("remove") => {
            let item = ctx.args.get(1).map(String::as_str);
            let quantity = ctx.args.get(2).and_then(|raw| raw.parse::<u32>().ok());
            match (item, quantity) {
                (Some(item), Some(quantity)) => {
                    let Some(material) = material_for(item) else {
                        return reply_backpacks(sink, Err(BackpackError::InvalidItem));
                    };
                    let view = service.open(player);
                    let available: u64 = view
                        .items
                        .iter()
                        .filter(|stack| stack.id == item.trim())
                        .map(|stack| u64::from(stack.quantity))
                        .sum();
                    if available < u64::from(quantity) {
                        return reply_backpacks(sink, Err(BackpackError::NotEnough));
                    }
                    let mut has_room = false;
                    let online = server.with_player(player, &mut |target| {
                        has_room = can_fit(
                            target.inventory(),
                            &[ItemStack {
                                id: item.trim().to_owned(),
                                quantity,
                            }],
                        );
                    });
                    if !online || !has_room {
                        return reply_backpacks(sink, Err(BackpackError::Full));
                    }
                    match service.remove_item(player, item, quantity) {
                        Ok(view) => {
                            if !add_to_inventory(server, player, &material, quantity) {
                                let _ = service.add_item(player, item, quantity);
                                return reply_backpacks(sink, Err(BackpackError::Full));
                            }
                            Ok(format!(
                                "{BACKPACKS_PREFIX} Removed {} x{}. Used {}/{} slots.",
                                item, quantity, view.used_slots, view.capacity
                            ))
                        }
                        Err(err) => Err(err),
                    }
                }
                _ => return CommandResult::Usage("/bp remove <item> <qty>".to_owned()),
            }
        }
        Some("clear") => {
            let view = service.open(player);
            if view.items.is_empty() {
                return reply_backpacks(
                    sink,
                    Ok(format!(
                        "{BACKPACKS_PREFIX} Backpack is already empty ({} slots).",
                        view.capacity
                    )),
                );
            }
            let mut has_room = false;
            let online = server.with_player(player, &mut |target| {
                has_room = can_fit(target.inventory(), &view.items);
            });
            if !online || !has_room {
                return reply_backpacks(sink, Err(BackpackError::Full));
            }
            if !deliver_items(server, player, &view.items) {
                return reply_backpacks(sink, Err(BackpackError::Full));
            }
            match service.clear_backpack(player) {
                Ok(cleared) => Ok(format!(
                    "{BACKPACKS_PREFIX} Cleared backpack ({} slots).",
                    cleared.capacity
                )),
                Err(err) => Err(err),
            }
        }
        Some(other) => {
            let message = format!("{BACKPACKS_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&message);
            return CommandResult::Usage(message);
        }
    };
    reply_backpacks(sink, result)
}

fn reply_backpacks(
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
    result: Result<String, BackpackError>,
) -> CommandResult {
    match result {
        Ok(message) => {
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Err(err) => {
            let message = format!("{BACKPACKS_PREFIX} {err}");
            sink.send_message(&message);
            CommandResult::Error(message)
        }
    }
}

fn resolve_player_arg(server: &mut dyn ServerContext, raw: &str) -> Option<PlayerId> {
    if let Ok(id) = raw.parse::<u128>() {
        return Some(PlayerId::new(id));
    }
    server.offline_player_by_name(raw).map(|player| player.id())
}

fn handle_backpacks_admin_command(
    service: &BackpackService,
    ctx: &CommandContext<'_>,
    server: &mut dyn ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    match ctx.args.first().map(String::as_str) {
        Some("set") => {
            let (Some(target), Some(tier)) = (ctx.args.get(1), ctx.args.get(2)) else {
                return CommandResult::Usage("/bpadmin set <player> <tier>".to_owned());
            };
            let Some(player) = resolve_player_arg(server, target) else {
                return reply_backpacks(sink, Err(BackpackError::InvalidPersistence));
            };
            match service.set_player_tier(player, tier) {
                Ok(capacity) => reply_backpacks(
                    sink,
                    Ok(format!(
                        "{BACKPACKS_PREFIX} Player {} tier set to {tier} ({capacity} slots).",
                        player.0
                    )),
                ),
                Err(err) => reply_backpacks(sink, Err(err)),
            }
        }
        Some("tier") => {
            let (Some(tier), Some(slots)) = (
                ctx.args.get(1),
                ctx.args.get(2).and_then(|raw| raw.parse::<usize>().ok()),
            ) else {
                return CommandResult::Usage("/bpadmin tier <tier> <slots>".to_owned());
            };
            match service.set_tier_capacity(tier, slots) {
                Ok(()) => reply_backpacks(
                    sink,
                    Ok(format!(
                        "{BACKPACKS_PREFIX} Tier {tier} now has {slots} slots."
                    )),
                ),
                Err(err) => reply_backpacks(sink, Err(err)),
            }
        }
        Some("bind") => {
            let (Some(permission), Some(tier)) = (ctx.args.get(1), ctx.args.get(2)) else {
                return CommandResult::Usage("/bpadmin bind <permission> <tier>".to_owned());
            };
            match service.set_permission_tier(permission, tier) {
                Ok(()) => reply_backpacks(
                    sink,
                    Ok(format!(
                        "{BACKPACKS_PREFIX} Bound permission {permission} to tier {tier}."
                    )),
                ),
                Err(err) => reply_backpacks(sink, Err(err)),
            }
        }
        Some("reload") => match service.load_state() {
            Ok(loaded) => reply_backpacks(
                sink,
                Ok(format!(
                    "{BACKPACKS_PREFIX} State reloaded (loaded={loaded})."
                )),
            ),
            Err(err) => {
                let message = format!("{BACKPACKS_PREFIX} Reload failed: {err}");
                sink.send_message(&message);
                CommandResult::Error(message)
            }
        },
        Some("status") | None => {
            let snapshot = service.panel_snapshot();
            let message = format!(
                "{BACKPACKS_PREFIX} backpacks={} used_slots={} tiers={} bindings={}",
                snapshot.backpacks,
                snapshot.used_slots,
                snapshot.tiers,
                snapshot.permission_bindings
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some(other) => {
            let message = format!("{BACKPACKS_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&message);
            CommandResult::Usage(message)
        }
    }
}

fn register_events(ctx: &mut PluginContext<'_>, service: Arc<BackpackService>) {
    ctx.subscribe::<PlayerJoinEvent>(EventPriority::Normal, move |event, server| {
        let nodes = service.permission_nodes();
        let mut granted = Vec::new();
        server.with_player(event.player, &mut |target| {
            for node in &nodes {
                if target.has_permission(node) || target.is_op() {
                    granted.push(node.clone());
                }
            }
        });
        let refs: Vec<&str> = granted.iter().map(String::as_str).collect();
        let _ = service.assign_by_permissions(event.player, &refs);
    });
}

impl Plugin for SunriseBackpacksPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        self.service.set_data_dir(ctx.data_dir());
        if let Err(err) = self.service.load_state() {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to load state: {err}"));
        }
        let command_service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("bp")
                .description("Open and manage your persistent backpack")
                .usage("/bp <view|add|remove|clear>")
                .subcommand(CommandSpec::new("view"))
                .subcommand(
                    CommandSpec::new("add")
                        .arg(ArgSpec::required("item"))
                        .arg(ArgSpec::required("qty")),
                )
                .subcommand(
                    CommandSpec::new("remove")
                        .arg(ArgSpec::required("item"))
                        .arg(ArgSpec::required("qty")),
                )
                .subcommand(CommandSpec::new("clear")),
            Box::new(move |command_ctx, server, sink| {
                handle_backpacks_command(&command_service, command_ctx, server, sink)
            }),
        )?;
        let admin_service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("bpadmin")
                .permission(ADMIN_PERMISSION)
                .description("Manage backpack tiers, bindings and player assignments")
                .usage("/bpadmin <set|tier|bind|reload|status>")
                .subcommand(
                    CommandSpec::new("set")
                        .arg(ArgSpec::required("player"))
                        .arg(ArgSpec::required("tier")),
                )
                .subcommand(
                    CommandSpec::new("tier")
                        .arg(ArgSpec::required("tier"))
                        .arg(ArgSpec::required("slots")),
                )
                .subcommand(
                    CommandSpec::new("bind")
                        .arg(ArgSpec::required("permission"))
                        .arg(ArgSpec::required("tier")),
                )
                .subcommand(CommandSpec::new("reload"))
                .subcommand(CommandSpec::new("status")),
            Box::new(move |command_ctx, server, sink| {
                handle_backpacks_admin_command(&admin_service, command_ctx, server, sink)
            }),
        )?;
        register_events(ctx, Arc::clone(&self.service));
        ctx.register_service(Arc::clone(&self.service))?;
        ctx.logger().info(PLUGIN_NAME, "enabled");
        Ok(())
    }

    fn on_disable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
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
    fn tier_configuration_validation() {
        let service = BackpackService::new();
        assert_eq!(
            service.set_tier_capacity("bad tier", 9),
            Err(BackpackError::InvalidTier)
        );
        assert_eq!(
            service.set_tier_capacity("vip", 10),
            Err(BackpackError::InvalidCapacity)
        );
        assert_eq!(
            service.set_tier_capacity("vip", 63),
            Err(BackpackError::InvalidCapacity)
        );
        ok(service.set_tier_capacity("custom", 45));
        assert_eq!(service.tier_capacity("custom"), Some(45));
        assert_eq!(
            service.set_permission_tier("sunrise.backpacks.custom", "missing"),
            Err(BackpackError::UnknownTier)
        );
        assert_eq!(
            service.set_permission_tier("", "vip"),
            Err(BackpackError::InvalidPermission)
        );
        ok(service.set_permission_tier("sunrise.backpacks.custom", "custom"));
        let capacity = ok(service.assign_by_permissions(
            PlayerId::new(1),
            &["sunrise.backpacks.custom", "sunrise.backpacks.vip"],
        ));
        assert_eq!(capacity, 45);
    }

    #[test]
    fn stacking_and_slot_limits() {
        let service = BackpackService::new();
        let player = PlayerId::new(2);
        assert_eq!(
            service.add_item(player, "", 1),
            Err(BackpackError::InvalidItem)
        );
        assert_eq!(
            service.add_item(player, "dirt", 0),
            Err(BackpackError::InvalidQuantity)
        );
        let view = ok(service.add_item(player, "dirt", 100));
        assert_eq!(view.capacity, 9);
        assert_eq!(view.used_slots, 2);
        assert_eq!(view.items[0].quantity, 64);
        assert_eq!(view.items[1].quantity, 36);
        assert_eq!(
            service.add_item(player, "stone", 64 * 8),
            Err(BackpackError::Full)
        );
        // failed add did not mutate
        assert_eq!(service.open(player).used_slots, 2);
        let view = ok(service.remove_item(player, "dirt", 70));
        assert_eq!(view.used_slots, 1);
        assert_eq!(view.items[0].quantity, 30);
        assert_eq!(
            service.remove_item(player, "dirt", 31),
            Err(BackpackError::NotEnough)
        );
        ok(service.remove_item(player, "dirt", 30));
        assert_eq!(service.open(player).used_slots, 0);
    }

    #[test]
    fn permission_sizing_and_resize_guard() {
        let service = BackpackService::new();
        let player = PlayerId::new(3);
        let capacity = ok(service.assign_by_permissions(player, &["sunrise.backpacks.vip"]));
        assert_eq!(capacity, 18);
        let view = ok(service.add_item(player, "gold_ingot", 64));
        assert_eq!(view.capacity, 18);
        ok(service.add_item(player, "iron_ingot", 64 * 10));
        assert_eq!(service.open(player).used_slots, 11);
        assert_eq!(
            service.set_player_tier(player, DEFAULT_TIER),
            Err(BackpackError::TooFullToShrink)
        );
        assert_eq!(
            service.set_tier_capacity("vip", 9),
            Err(BackpackError::TooFullToShrink)
        );
        ok(service.set_tier_capacity("vip", 27));
        assert_eq!(service.open(player).capacity, 27);
    }

    #[test]
    fn persistence_round_trip_and_validation() {
        let service = BackpackService::new();
        let player = PlayerId::new(4);
        let friend = PlayerId::new(5);
        ok(service.assign_by_permissions(friend, &["sunrise.backpacks.premium"]));
        ok(service.add_item(player, "diamond", 10));
        ok(service.add_item(friend, "emerald", 70));
        let json = service.export_json();

        let restored = BackpackService::new();
        assert_eq!(ok(restored.import_json(&json)), 2);
        let view = restored.open(player);
        assert_eq!(view.used_slots, 1);
        assert_eq!(
            view.items[0],
            ItemStack {
                id: "diamond".to_owned(),
                quantity: 10
            }
        );
        let friend_view = restored.open(friend);
        assert_eq!(friend_view.capacity, 27);
        assert_eq!(friend_view.used_slots, 2);

        assert_eq!(
            restored.import_json("not json"),
            Err(BackpackError::InvalidPersistence)
        );
        let bad = r#"[{"owner":1,"tier":"default","capacity":9,"slots":[{"slot":99,"item":{"id":"dirt","quantity":1}}]}]"#;
        assert_eq!(
            restored.import_json(bad),
            Err(BackpackError::InvalidPersistence)
        );
    }

    #[test]
    fn crash_restart_restores_tiers_and_backpacks() {
        let dir =
            std::env::temp_dir().join(format!("sunrise-backpacks-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ok(std::fs::create_dir_all(&dir));
        let service = BackpackService::new();
        service.set_data_dir(dir.clone());
        let player = PlayerId::new(8);
        ok(service.set_tier_capacity("vip", 27));
        ok(service.assign_by_permissions(player, &["sunrise.backpacks.vip"]));
        ok(service.add_item(player, "diamond", 12));
        ok(service.persist_state());

        let restarted = BackpackService::new();
        restarted.set_data_dir(dir.clone());
        assert!(ok(restarted.load_state()));
        let view = restarted.open(player);
        assert_eq!(view.capacity, 27);
        assert_eq!(view.used_slots, 1);
        assert_eq!(view.items[0].quantity, 12);
        assert_eq!(restarted.tier_capacity("vip"), Some(27));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn join_hook_resizes_by_permission() {
        use sunrise_plugin_sdk::event::dispatch_event_observe;
        use sunrise_plugin_sdk::events::player::PlayerJoinEvent;
        use sunrise_plugin_sdk::identity::WorldId;
        use sunrise_plugin_sdk::player::MockPlayer;
        use sunrise_plugin_sdk::spatial::Location;
        let dir =
            std::env::temp_dir().join(format!("sunrise-backpacks-join-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ok(std::fs::create_dir_all(&dir));
        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        let world = ok(WorldId::new("world"));
        let player = PlayerId::new(21);
        let mut mock = MockPlayer::new(player, "Steve", Location::at(world, 0.0, 64.0, 0.0));
        mock.set_permission("sunrise.backpacks.premium", true);
        host.server_mut().add_player(mock);
        let mut manager = PluginManager::new();
        let plugin = SunriseBackpacksPlugin::new();
        let service = plugin.service();
        assert!(manager.register(Box::new(plugin)).is_ok());
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let mut event = PlayerJoinEvent {
            player,
            join_message: None,
        };
        ok(dispatch_event_observe(&mut host, &mut event));
        assert_eq!(service.open(player).capacity, 27);
        assert_eq!(service.open(player).tier, "premium");
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_has_no_contents_and_lifecycle() {
        let dir = std::env::temp_dir().join(format!(
            "sunrise-backpacks-lifecycle-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let service = BackpackService::new();
        ok(service.add_item(PlayerId::new(6), "secret_item", 5));
        let json = service.panel_snapshot_json();
        assert!(!json.contains("secret_item"));
        let value: serde_json::Value = ok(serde_json::from_str(&json));
        assert_eq!(value["plugin"], PLUGIN_NAME);
        assert_eq!(value["backpacks"], 1);
        assert_eq!(value["used_slots"], 1);
        let _ = format!("{:?}", service.panel_descriptor());

        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        let mut manager = PluginManager::new();
        assert!(
            manager
                .register(Box::new(SunriseBackpacksPlugin::new()))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
