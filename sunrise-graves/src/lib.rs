#![forbid(unsafe_code)]
//! `sunrise-graves`: secure death graves with expiry, owner/unlock-key recovery and item returns.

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
use sunrise_plugin_sdk::events::block::{BlockBreakEvent, BlockPlaceEvent};
use sunrise_plugin_sdk::events::player::PlayerDeathEvent;
use sunrise_plugin_sdk::identity::{PlayerId, WorldId};
use sunrise_plugin_sdk::inventory::Inventory;
use sunrise_plugin_sdk::item::{ItemStack, MaterialId};
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext, ServerContext};
use sunrise_plugin_sdk::spatial::BlockPos;
use sunrise_plugin_sdk::world::BlockState;

mod storage;
use crate::storage::{atomic_write, confined_read_path, confined_write_path};

pub const PLUGIN_NAME: &str = "sunrise-graves";
pub const ADMIN_PERMISSION: &str = "sunrise.graves.admin";
pub const STATE_FILE: &str = "graves-state.json";
const STATE_VERSION: u32 = 1;
pub const GRAVES_PREFIX: &str = "[Graves]";
pub const DEFAULT_TTL_MS: u64 = 30 * 60 * 1_000;
pub const MAX_TTL_MS: u64 = 7 * 24 * 60 * 60 * 1_000;
pub const MAX_ITEMS: usize = 64;
pub const MAX_ITEM_NAME_LEN: usize = 64;
pub const MAX_QUANTITY: u32 = 100_000;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct GraveItem {
    pub id: String,
    pub quantity: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraveLocation {
    pub world: String,
    pub x: i32,
    pub y: i32,
    pub z: i32,
}

impl GraveLocation {
    #[must_use]
    pub fn new(world: &str, x: i32, y: i32, z: i32) -> Self {
        Self {
            world: world.to_owned(),
            x,
            y,
            z,
        }
    }

    #[must_use]
    pub fn is_valid(&self) -> bool {
        valid_world(&self.world)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GraveView {
    pub id: u64,
    pub owner: PlayerId,
    pub world: String,
    pub x: i32,
    pub y: i32,
    pub z: i32,
    pub item_count: usize,
    pub total_items: u64,
    pub expires_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CreatedGrave {
    pub view: GraveView,
    pub unlock_key: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RecoveredItems {
    pub grave_id: u64,
    pub owner: PlayerId,
    pub recovered_by: PlayerId,
    pub items: Vec<GraveItem>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GraveError {
    InvalidWorld,
    InvalidItems,
    InvalidTtl,
    UnknownGrave,
    Unauthorized,
    Expired,
}

impl fmt::Display for GraveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidWorld => f.write_str("grave world must be 1-64 characters"),
            Self::InvalidItems => f.write_str("grave needs 1-64 valid item stacks"),
            Self::InvalidTtl => f.write_str("grave expiry must be between 1ms and 7 days"),
            Self::UnknownGrave => f.write_str("grave was not found"),
            Self::Unauthorized => f.write_str("owner or valid unlock key required"),
            Self::Expired => f.write_str("grave has expired"),
        }
    }
}

impl std::error::Error for GraveError {}

struct Grave {
    owner: PlayerId,
    location: GraveLocation,
    items: Vec<GraveItem>,
    expires_at_ms: u64,
    unlock_key: String,
}

impl Grave {
    fn view(&self, id: u64) -> GraveView {
        GraveView {
            id,
            owner: self.owner,
            world: self.location.world.clone(),
            x: self.location.x,
            y: self.location.y,
            z: self.location.z,
            item_count: self.items.len(),
            total_items: self.items.iter().map(|item| u64::from(item.quantity)).sum(),
            expires_at_ms: self.expires_at_ms,
        }
    }

    fn matches_key(&self, key: &str) -> bool {
        self.unlock_key == key
    }
}

struct GraveState {
    graves: BTreeMap<u64, Grave>,
    next_id: u64,
    ttl_ms: u64,
    seed: u64,
    total_created: u64,
    total_recovered: u64,
    total_expired: u64,
    revision: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredGrave {
    id: u64,
    owner: PlayerId,
    location: GraveLocation,
    items: Vec<GraveItem>,
    expires_at_ms: u64,
    unlock_key: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    graves: Vec<StoredGrave>,
    #[serde(default)]
    next_id: u64,
    #[serde(default)]
    ttl_ms: u64,
    #[serde(default)]
    seed: u64,
    #[serde(default)]
    total_created: u64,
    #[serde(default)]
    total_recovered: u64,
    #[serde(default)]
    total_expired: u64,
}

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn valid_world(world: &str) -> bool {
    let trimmed = world.trim();
    !trimmed.is_empty() && trimmed.len() <= 64 && !trimmed.chars().any(char::is_control)
}

fn normalize_items(items: Vec<GraveItem>) -> Result<Vec<GraveItem>, GraveError> {
    if items.is_empty() || items.len() > MAX_ITEMS {
        return Err(GraveError::InvalidItems);
    }
    let mut merged: BTreeMap<String, u32> = BTreeMap::new();
    for item in items {
        let id = item.id.trim();
        if id.is_empty()
            || id.len() > MAX_ITEM_NAME_LEN
            || id.chars().any(char::is_control)
            || item.quantity == 0
            || item.quantity > MAX_QUANTITY
        {
            return Err(GraveError::InvalidItems);
        }
        let slot = merged.entry(id.to_owned()).or_insert(0);
        let Some(total) = slot.checked_add(item.quantity) else {
            return Err(GraveError::InvalidItems);
        };
        if total > MAX_QUANTITY {
            return Err(GraveError::InvalidItems);
        }
        *slot = total;
    }
    Ok(merged
        .into_iter()
        .map(|(id, quantity)| GraveItem { id, quantity })
        .collect())
}

pub struct GraveService {
    state: Mutex<GraveState>,
    data_dir: Mutex<Option<PathBuf>>,
    write_lock: Arc<Mutex<()>>,
    last_written_revision: Arc<Mutex<u64>>,
}

impl GraveService {
    #[must_use]
    pub fn new() -> Self {
        Self::with_seed(DEFAULT_TTL_MS, 0x6d2b_79f5_0000_0001)
    }

    #[must_use]
    pub fn with_seed(ttl_ms: u64, seed: u64) -> Self {
        Self {
            state: Mutex::new(GraveState {
                graves: BTreeMap::new(),
                next_id: 1,
                ttl_ms: ttl_ms.clamp(1, MAX_TTL_MS),
                seed,
                total_created: 0,
                total_recovered: 0,
                total_expired: 0,
                revision: 0,
            }),
            data_dir: Mutex::new(None),
            write_lock: Arc::new(Mutex::new(())),
            last_written_revision: Arc::new(Mutex::new(0)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, GraveState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set_data_dir(&self, dir: PathBuf) {
        *self.data_dir.lock().unwrap_or_else(PoisonError::into_inner) = Some(dir);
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
            graves: state
                .graves
                .iter()
                .map(|(id, grave)| StoredGrave {
                    id: *id,
                    owner: grave.owner,
                    location: grave.location.clone(),
                    items: grave.items.clone(),
                    expires_at_ms: grave.expires_at_ms,
                    unlock_key: grave.unlock_key.clone(),
                })
                .collect(),
            next_id: state.next_id,
            ttl_ms: state.ttl_ms,
            seed: state.seed,
            total_created: state.total_created,
            total_recovered: state.total_recovered,
            total_expired: state.total_expired,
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
        state.graves = stored
            .graves
            .into_iter()
            .map(|grave| {
                (
                    grave.id,
                    Grave {
                        owner: grave.owner,
                        location: grave.location,
                        items: grave.items,
                        expires_at_ms: grave.expires_at_ms,
                        unlock_key: grave.unlock_key,
                    },
                )
            })
            .collect();
        state.next_id = stored.next_id.max(
            state
                .graves
                .keys()
                .copied()
                .max()
                .unwrap_or(0)
                .saturating_add(1),
        );
        if stored.ttl_ms > 0 {
            state.ttl_ms = stored.ttl_ms.clamp(1, MAX_TTL_MS);
        }
        if stored.seed != 0 {
            state.seed = stored.seed;
        }
        state.total_created = stored.total_created;
        state.total_recovered = stored.total_recovered;
        state.total_expired = stored.total_expired;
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

    pub fn set_ttl_ms(&self, ttl_ms: u64) -> Result<(), GraveError> {
        if ttl_ms == 0 || ttl_ms > MAX_TTL_MS {
            return Err(GraveError::InvalidTtl);
        }
        let mut state = self.lock();
        state.ttl_ms = ttl_ms;
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(())
    }

    #[must_use]
    pub fn ttl_ms(&self) -> u64 {
        self.lock().ttl_ms
    }

    pub fn create_grave(
        &self,
        owner: PlayerId,
        location: GraveLocation,
        items: Vec<GraveItem>,
        now_ms: u64,
    ) -> Result<CreatedGrave, GraveError> {
        if !location.is_valid() {
            return Err(GraveError::InvalidWorld);
        }
        let items = normalize_items(items)?;
        let mut state = self.lock();
        let id = state.next_id;
        state.next_id = state.next_id.saturating_add(1);
        let expires_at_ms = now_ms.saturating_add(state.ttl_ms);
        let key_material = splitmix64(&mut state.seed) ^ (id << 17) ^ (owner.0 as u64);
        let unlock_key = format!("G-{key_material:016x}");
        let location = GraveLocation {
            world: location.world.trim().to_owned(),
            x: location.x,
            y: location.y,
            z: location.z,
        };
        let grave = Grave {
            owner,
            location,
            items,
            expires_at_ms,
            unlock_key: unlock_key.clone(),
        };
        let view = grave.view(id);
        state.graves.insert(id, grave);
        state.total_created = state.total_created.saturating_add(1);
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(CreatedGrave { view, unlock_key })
    }

    fn purge_expired_locked(state: &mut GraveState, now_ms: u64) -> usize {
        let expired_ids: Vec<u64> = state
            .graves
            .iter()
            .filter(|(_, grave)| grave.expires_at_ms <= now_ms)
            .map(|(id, _)| *id)
            .collect();
        let removed = expired_ids.len();
        for id in expired_ids {
            state.graves.remove(&id);
        }
        if removed > 0 {
            state.total_expired = state
                .total_expired
                .saturating_add(u64::try_from(removed).unwrap_or(u64::MAX));
            state.revision = state.revision.saturating_add(1);
        }
        removed
    }

    pub fn purge_expired(&self, now_ms: u64) -> usize {
        self.purge_expired_details(now_ms).len()
    }

    pub fn purge_expired_details(&self, now_ms: u64) -> Vec<GraveView> {
        let mut state = self.lock();
        let expired: Vec<GraveView> = state
            .graves
            .iter()
            .filter(|(_, grave)| grave.expires_at_ms <= now_ms)
            .map(|(id, grave)| grave.view(*id))
            .collect();
        let removed = Self::purge_expired_locked(&mut state, now_ms);
        if removed > 0 {
            drop(state);
            self.persist_state_async();
        }
        expired
    }

    #[must_use]
    pub fn grave_at(&self, world: &str, x: i32, y: i32, z: i32) -> Option<(u64, PlayerId)> {
        self.lock()
            .graves
            .iter()
            .find(|(_, grave)| {
                grave.location.world == world
                    && grave.location.x == x
                    && grave.location.y == y
                    && grave.location.z == z
            })
            .map(|(id, grave)| (*id, grave.owner))
    }

    fn authorize<'a>(
        state: &'a mut GraveState,
        actor: PlayerId,
        id: u64,
        key: Option<&str>,
        now_ms: u64,
    ) -> Result<&'a Grave, GraveError> {
        let expired = state
            .graves
            .get(&id)
            .filter(|grave| grave.expires_at_ms <= now_ms)
            .is_some();
        if expired {
            state.graves.remove(&id);
            state.total_expired = state.total_expired.saturating_add(1);
            state.revision = state.revision.saturating_add(1);
            return Err(GraveError::Expired);
        }
        let Some(grave) = state.graves.get(&id) else {
            return Err(GraveError::UnknownGrave);
        };
        let authorized =
            grave.owner == actor || key.is_some_and(|candidate| grave.matches_key(candidate));
        if !authorized {
            return Err(GraveError::Unauthorized);
        }
        match state.graves.get(&id) {
            Some(grave) => Ok(grave),
            None => Err(GraveError::UnknownGrave),
        }
    }

    pub fn inspect(
        &self,
        actor: PlayerId,
        id: u64,
        key: Option<&str>,
        now_ms: u64,
    ) -> Result<GraveView, GraveError> {
        let mut state = self.lock();
        let view = {
            let grave = Self::authorize(&mut state, actor, id, key, now_ms)?;
            grave.view(id)
        };
        Ok(view)
    }

    pub fn recover(
        &self,
        actor: PlayerId,
        id: u64,
        key: Option<&str>,
        now_ms: u64,
    ) -> Result<RecoveredItems, GraveError> {
        let mut state = self.lock();
        {
            Self::authorize(&mut state, actor, id, key, now_ms)?;
        }
        let Some(grave) = state.graves.remove(&id) else {
            return Err(GraveError::UnknownGrave);
        };
        state.total_recovered = state.total_recovered.saturating_add(1);
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(RecoveredItems {
            grave_id: id,
            owner: grave.owner,
            recovered_by: actor,
            items: grave.items,
        })
    }

    #[must_use]
    pub fn inspect_items(&self, id: u64) -> Option<Vec<GraveItem>> {
        self.lock().graves.get(&id).map(|grave| grave.items.clone())
    }

    #[must_use]
    pub fn active_graves(&self, owner: Option<PlayerId>, now_ms: u64) -> Vec<GraveView> {
        let mut state = self.lock();
        Self::purge_expired_locked(&mut state, now_ms);
        state
            .graves
            .iter()
            .filter(|(_, grave)| owner.is_none_or(|player| grave.owner == player))
            .map(|(id, grave)| grave.view(*id))
            .collect()
    }

    #[must_use]
    pub fn panel_snapshot(&self) -> GravePanelSnapshot {
        let state = self.lock();
        let total_items: u64 = state
            .graves
            .values()
            .flat_map(|grave| grave.items.iter())
            .map(|item| u64::from(item.quantity))
            .sum();
        GravePanelSnapshot {
            plugin: PLUGIN_NAME.to_owned(),
            active_graves: state.graves.len(),
            stored_items: total_items,
            total_created: state.total_created,
            total_recovered: state.total_recovered,
            total_expired: state.total_expired,
            ttl_ms: state.ttl_ms,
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
        let lines = vec![
            format!("ttl_ms: {}", snapshot.ttl_ms),
            format!("active_graves: {}", snapshot.active_graves),
            format!("total_recovered: {}", snapshot.total_recovered),
        ];
        PanelDescriptor::new(PLUGIN_NAME, Component::text("Sunrise Graves"))
            .with_revision(snapshot.revision)
            .with_widgets(vec![
                PanelWidget::metric("active_graves", snapshot.active_graves as f64),
                PanelWidget::metric("stored_items", snapshot.stored_items as f64),
                PanelWidget::metric("total_created", snapshot.total_created as f64),
                PanelWidget::metric("total_expired", snapshot.total_expired as f64),
                PanelWidget::log(lines),
            ])
    }
}

impl Default for GraveService {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GravePanelSnapshot {
    pub plugin: String,
    pub active_graves: usize,
    pub stored_items: u64,
    pub total_created: u64,
    pub total_recovered: u64,
    pub total_expired: u64,
    pub ttl_ms: u64,
    pub revision: u64,
}

pub fn plugin_meta() -> PluginMeta {
    PluginMeta::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION")).with_api_version(ApiVersion::new(8, 0))
}

pub struct SunriseGravesPlugin {
    meta: PluginMeta,
    service: Arc<GraveService>,
}

impl SunriseGravesPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self::with_service(Arc::new(GraveService::new()))
    }

    #[must_use]
    pub fn with_service(service: Arc<GraveService>) -> Self {
        Self {
            meta: plugin_meta(),
            service,
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<GraveService> {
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

impl Default for SunriseGravesPlugin {
    fn default() -> Self {
        Self::new()
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

fn material_for(item: &str) -> Option<MaterialId> {
    MaterialId::parse(item)
        .or_else(|_| MaterialId::minecraft(item))
        .ok()
}

fn can_fit_items(inv: &Inventory, items: &[GraveItem]) -> bool {
    let mut probe = inv.clone();
    for item in items {
        let Some(material) = material_for(&item.id) else {
            return false;
        };
        let mut remaining = item.quantity;
        while remaining > 0 {
            let chunk = remaining.min(64);
            let Ok(stack) = ItemStack::new(material.clone(), u8::try_from(chunk).unwrap_or(64))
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

fn deliver_items(server: &mut dyn ServerContext, player: PlayerId, items: &[GraveItem]) -> bool {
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
                let chunk = remaining.min(64);
                let Ok(stack) = ItemStack::new(material.clone(), u8::try_from(chunk).unwrap_or(64))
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

fn marker_material() -> MaterialId {
    MaterialId::vanilla("chest")
}

fn set_marker(server: &mut dyn ServerContext, world: &WorldId, x: i32, y: i32, z: i32) {
    server.with_world(world, &mut |world_view| {
        let pos = BlockPos::new(x, y, z);
        if world_view.get_block(pos).material.key().key() == "air" {
            let _ = world_view.set_block(pos, BlockState::new(marker_material()));
        }
    });
}

fn clear_marker(server: &mut dyn ServerContext, world: &str, x: i32, y: i32, z: i32) {
    if let Ok(world_id) = WorldId::new(world.to_owned()) {
        server.with_world(&world_id, &mut |world_view| {
            let pos = BlockPos::new(x, y, z);
            if world_view.get_block(pos).material.key().key() == "chest" {
                let _ = world_view.set_block(pos, BlockState::air());
            }
        });
    }
}

fn handle_grave_command(
    service: &GraveService,
    ctx: &CommandContext<'_>,
    server: &mut dyn ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(player) = ctx.actor.player_id() else {
        let message = format!("{GRAVES_PREFIX} Player-only command.");
        sink.send_message(&message);
        return CommandResult::Error(message);
    };
    let now = now_ms();
    let reply = |sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
                 result: Result<String, GraveError>|
     -> CommandResult {
        match result {
            Ok(message) => {
                sink.send_message(&message);
                CommandResult::Ok(Some(message))
            }
            Err(err) => {
                let message = format!("{GRAVES_PREFIX} {err}");
                sink.send_message(&message);
                CommandResult::Error(message)
            }
        }
    };
    match ctx.args.first().map(String::as_str) {
        None | Some("list") => {
            let graves = service.active_graves(Some(player), now);
            let message = if graves.is_empty() {
                format!("{GRAVES_PREFIX} You have no active graves.")
            } else {
                let lines: Vec<String> = graves
                    .iter()
                    .map(|grave| {
                        format!(
                            "#{} {} ({},{},{}) {} items",
                            grave.id, grave.world, grave.x, grave.y, grave.z, grave.total_items
                        )
                    })
                    .collect();
                format!("{GRAVES_PREFIX} {}", lines.join(" | "))
            };
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some("info") => {
            let Some(id) = ctx.args.get(1).and_then(|raw| raw.parse::<u64>().ok()) else {
                return CommandResult::Usage("/grave info <id> [key]".to_owned());
            };
            let key = ctx.args.get(2).map(String::as_str);
            reply(
                sink,
                service.inspect(player, id, key, now).map(|view| {
                    format!(
                        "{GRAVES_PREFIX} Grave #{} at {} ({},{},{}) with {} items, expires at {}.",
                        view.id,
                        view.world,
                        view.x,
                        view.y,
                        view.z,
                        view.total_items,
                        view.expires_at_ms
                    )
                }),
            )
        }
        Some("recover") => {
            let Some(id) = ctx.args.get(1).and_then(|raw| raw.parse::<u64>().ok()) else {
                return CommandResult::Usage("/grave recover <id> [key]".to_owned());
            };
            let key = ctx.args.get(2).map(String::as_str);
            let view = match service.inspect(player, id, key, now) {
                Ok(view) => view,
                Err(err) => return reply(sink, Err(err)),
            };
            let Some(full_items) = service.inspect_items(id) else {
                return reply(sink, Err(GraveError::UnknownGrave));
            };
            let mut has_room = false;
            let online = server.with_player(player, &mut |target| {
                has_room = can_fit_items(target.inventory(), &full_items);
            });
            if !online || !has_room {
                return reply(sink, Err(GraveError::InvalidItems));
            }
            match service.recover(player, id, key, now) {
                Ok(recovered) => {
                    if !deliver_items(server, player, &recovered.items) {
                        let _ = service.create_grave(
                            recovered.owner,
                            GraveLocation::new(&view.world, view.x, view.y, view.z),
                            recovered.items,
                            now,
                        );
                        return reply(sink, Err(GraveError::InvalidItems));
                    }
                    clear_marker(server, &view.world, view.x, view.y, view.z);
                    reply(
                        sink,
                        Ok(format!(
                            "{GRAVES_PREFIX} Recovered {} stacks from grave #{}.",
                            recovered.items.len(),
                            recovered.grave_id
                        )),
                    )
                }
                Err(err) => reply(sink, Err(err)),
            }
        }
        Some(other) => {
            let message = format!("{GRAVES_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&message);
            CommandResult::Usage(message)
        }
    }
}

fn handle_grave_admin_command(
    service: &GraveService,
    ctx: &CommandContext<'_>,
    server: &mut dyn ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    match ctx.args.first().map(String::as_str) {
        Some("purge") => {
            let expired = service.purge_expired_details(now_ms());
            for grave in &expired {
                clear_marker(server, &grave.world, grave.x, grave.y, grave.z);
            }
            let message = format!("{GRAVES_PREFIX} Purged {} expired graves.", expired.len());
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some("reload") => match service.load_state() {
            Ok(loaded) => {
                let message = format!("{GRAVES_PREFIX} State reloaded (loaded={loaded}).");
                sink.send_message(&message);
                CommandResult::Ok(Some(message))
            }
            Err(err) => {
                let message = format!("{GRAVES_PREFIX} Reload failed: {err}");
                sink.send_message(&message);
                CommandResult::Error(message)
            }
        },
        Some("status") | None => {
            let snapshot = service.panel_snapshot();
            let message = format!(
                "{GRAVES_PREFIX} active={} created={} recovered={} expired={} ttl={}ms",
                snapshot.active_graves,
                snapshot.total_created,
                snapshot.total_recovered,
                snapshot.total_expired,
                snapshot.ttl_ms
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some(other) => {
            let message = format!("{GRAVES_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&message);
            CommandResult::Usage(message)
        }
    }
}

fn register_events(ctx: &mut PluginContext<'_>, service: Arc<GraveService>) {
    let death_service = Arc::clone(&service);
    ctx.subscribe::<PlayerDeathEvent>(EventPriority::Normal, move |event, server| {
        if event.cancelled {
            return;
        }
        let mut location: Option<sunrise_plugin_sdk::spatial::Location> = None;
        let mut inventory_items: Vec<GraveItem> = Vec::new();
        server.with_player(event.player, &mut |target| {
            location = Some(target.location());
            let contents = target.inventory().get_contents();
            for stack in contents.into_iter().flatten() {
                if stack.is_empty() {
                    continue;
                }
                let id = stack.material.key().key().to_owned();
                if let Some(existing) = inventory_items.iter_mut().find(|item| item.id == id) {
                    existing.quantity = existing.quantity.saturating_add(u32::from(stack.amount));
                } else {
                    inventory_items.push(GraveItem {
                        id,
                        quantity: u32::from(stack.amount),
                    });
                }
            }
            let size = target.inventory().size();
            let _ = target.inventory_mut().set_contents(vec![None; size]);
        });
        let mut items: Vec<GraveItem> = Vec::new();
        if !event.drops.is_empty() {
            for stack in &event.drops {
                if stack.is_empty() {
                    continue;
                }
                let id = stack.material.key().key().to_owned();
                if let Some(existing) = items.iter_mut().find(|item| item.id == id) {
                    existing.quantity = existing.quantity.saturating_add(u32::from(stack.amount));
                } else {
                    items.push(GraveItem {
                        id,
                        quantity: u32::from(stack.amount),
                    });
                }
            }
        } else {
            items = inventory_items;
        }
        if items.is_empty() {
            return;
        }
        let Some(location) = location else {
            return;
        };
        let grave_location = GraveLocation::new(
            location.world.as_str(),
            location.block_pos().x,
            location.block_pos().y,
            location.block_pos().z,
        );
        match death_service.create_grave(event.player, grave_location, items, now_ms()) {
            Ok(created) => {
                event.drops.clear();
                event.keep_inventory = true;
                set_marker(
                    server,
                    &location.world,
                    created.view.x,
                    created.view.y,
                    created.view.z,
                );
            }
            Err(err) => {
                server
                    .logger()
                    .warn(PLUGIN_NAME, &format!("failed to create death grave: {err}"));
            }
        }
    });
    let break_service = Arc::clone(&service);
    ctx.subscribe::<BlockBreakEvent>(EventPriority::Normal, move |event, server| {
        if event.cancelled {
            return;
        }
        let world = event.world.as_str().to_owned();
        let Some((id, owner)) =
            break_service.grave_at(&world, event.pos.x, event.pos.y, event.pos.z)
        else {
            return;
        };
        event.cancelled = true;
        if event.player != owner {
            return;
        }
        let now = now_ms();
        let Some(items) = break_service.inspect_items(id) else {
            return;
        };
        let mut has_room = false;
        let online = server.with_player(event.player, &mut |target| {
            has_room = can_fit_items(target.inventory(), &items);
        });
        if !online || !has_room {
            return;
        }
        if let Ok(recovered) = break_service.recover(event.player, id, None, now)
            && deliver_items(server, event.player, &recovered.items)
        {
            clear_marker(server, &world, event.pos.x, event.pos.y, event.pos.z);
        }
    });
    let place_service = Arc::clone(&service);
    ctx.subscribe::<BlockPlaceEvent>(EventPriority::Normal, move |event, _server| {
        if event.cancelled {
            return;
        }
        let world = event.world.as_str();
        if place_service
            .grave_at(world, event.pos.x, event.pos.y, event.pos.z)
            .is_some()
        {
            event.cancelled = true;
        }
    });
}

impl Plugin for SunriseGravesPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        self.service.set_data_dir(ctx.data_dir());
        if let Err(err) = self.service.load_state() {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to load state: {err}"));
        }
        let _ = self.service.purge_expired(now_ms());
        let command_service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("grave")
                .description("Inspect and recover your death graves")
                .usage("/grave <list|info|recover>")
                .subcommand(CommandSpec::new("list"))
                .subcommand(
                    CommandSpec::new("info")
                        .arg(ArgSpec::required("id"))
                        .arg(ArgSpec::optional("key")),
                )
                .subcommand(
                    CommandSpec::new("recover")
                        .arg(ArgSpec::required("id"))
                        .arg(ArgSpec::optional("key")),
                ),
            Box::new(move |command_ctx, server, sink| {
                handle_grave_command(&command_service, command_ctx, server, sink)
            }),
        )?;
        let admin_service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("graveadmin")
                .permission(ADMIN_PERMISSION)
                .description("Purge expired graves and inspect status")
                .usage("/graveadmin <purge|reload|status>")
                .subcommand(CommandSpec::new("purge"))
                .subcommand(CommandSpec::new("reload"))
                .subcommand(CommandSpec::new("status")),
            Box::new(move |command_ctx, server, sink| {
                handle_grave_admin_command(&admin_service, command_ctx, server, sink)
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
    use sunrise_plugin_sdk::server::Server as _;

    fn ok<T, E: fmt::Display>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("unexpected error: {err}"),
        }
    }

    fn item(id: &str, quantity: u32) -> GraveItem {
        GraveItem {
            id: id.to_owned(),
            quantity,
        }
    }

    fn loc(world: &str, x: i32, y: i32, z: i32) -> GraveLocation {
        GraveLocation::new(world, x, y, z)
    }

    #[test]
    fn create_validation_and_merge() {
        let service = GraveService::with_seed(1_000, 9);
        let owner = PlayerId::new(1);
        assert_eq!(
            service.create_grave(owner, loc(" ", 0, 64, 0), vec![item("diamond", 1)], 0),
            Err(GraveError::InvalidWorld)
        );
        assert_eq!(
            service.create_grave(owner, loc("world", 0, 64, 0), vec![], 0),
            Err(GraveError::InvalidItems)
        );
        assert_eq!(
            service.create_grave(owner, loc("world", 0, 64, 0), vec![item("diamond", 0)], 0),
            Err(GraveError::InvalidItems)
        );
        assert_eq!(service.set_ttl_ms(0), Err(GraveError::InvalidTtl));
        let created = ok(service.create_grave(
            owner,
            loc("world", 10, 70, -5),
            vec![
                item("diamond", 2),
                item("diamond", 3),
                item("iron_ingot", 7),
            ],
            1_000,
        ));
        assert_eq!(created.view.id, 1);
        assert_eq!(created.view.item_count, 2);
        assert_eq!(created.view.total_items, 12);
        assert_eq!(created.view.expires_at_ms, 2_000);
        assert!(created.unlock_key.starts_with("G-"));
        ok(service.set_ttl_ms(MAX_TTL_MS));
    }

    #[test]
    fn owner_and_key_recovery() {
        let service = GraveService::with_seed(1_000, 21);
        let owner = PlayerId::new(5);
        let friend = PlayerId::new(6);
        let stranger = PlayerId::new(7);
        let items = vec![item("diamond", 4)];
        let created = ok(service.create_grave(owner, loc("world", 0, 64, 0), items, 0));

        assert_eq!(
            service.inspect(stranger, 1, None, 100),
            Err(GraveError::Unauthorized)
        );
        assert_eq!(
            service.recover(stranger, 1, Some("G-wrong"), 100),
            Err(GraveError::Unauthorized)
        );
        let view = ok(service.inspect(friend, 1, Some(&created.unlock_key), 100));
        assert_eq!(view.owner, owner);
        let recovered = ok(service.recover(friend, 1, Some(&created.unlock_key), 100));
        assert_eq!(recovered.items, vec![item("diamond", 4)]);
        assert_eq!(
            service.recover(owner, 1, None, 100),
            Err(GraveError::UnknownGrave)
        );

        let created2 = ok(service.create_grave(
            owner,
            loc("world", 0, 64, 0),
            vec![item("iron_ingot", 1)],
            100,
        ));
        let own_recovery = ok(service.recover(owner, created2.view.id, None, 200));
        assert_eq!(own_recovery.owner, owner);
        assert_eq!(service.panel_snapshot().total_recovered, 2);
    }

    #[test]
    fn expiry_and_purge() {
        let service = GraveService::with_seed(1_000, 33);
        let owner = PlayerId::new(3);
        ok(service.create_grave(
            owner,
            loc("world", 0, 64, 0),
            vec![item("gold_ingot", 2)],
            100,
        ));
        ok(service.create_grave(
            owner,
            loc("world", 1, 64, 0),
            vec![item("iron_ingot", 2)],
            600,
        ));
        assert_eq!(service.purge_expired(1_099), 0);
        assert_eq!(
            service.recover(owner, 1, None, 1_100),
            Err(GraveError::Expired)
        );
        assert_eq!(service.panel_snapshot().total_expired, 1);
        let active = service.active_graves(Some(owner), 1_200);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, 2);
        assert_eq!(service.purge_expired(2_000), 1);
        assert_eq!(service.active_graves(None, 2_000).len(), 0);
    }

    #[test]
    fn crash_restart_restores_graves_and_keys() {
        let dir =
            std::env::temp_dir().join(format!("sunrise-graves-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ok(std::fs::create_dir_all(&dir));
        let service = GraveService::with_seed(5_000, 77);
        service.set_data_dir(dir.clone());
        let owner = PlayerId::new(4);
        let created = ok(service.create_grave(
            owner,
            loc("world", 1, 64, 2),
            vec![item("diamond", 3)],
            1_000,
        ));
        ok(service.persist_state());

        let restarted = GraveService::with_seed(1_000, 1);
        restarted.set_data_dir(dir.clone());
        assert!(ok(restarted.load_state()));
        assert_eq!(restarted.panel_snapshot().active_graves, 1);
        assert_eq!(restarted.panel_snapshot().ttl_ms, 5_000);
        let recovered =
            ok(restarted.recover(owner, created.view.id, Some(&created.unlock_key), 2_000));
        assert_eq!(recovered.items, vec![item("diamond", 3)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn death_hook_captures_inventory_into_protected_grave() {
        use sunrise_plugin_sdk::event::dispatch_event;
        use sunrise_plugin_sdk::events::player::PlayerDeathEvent;
        use sunrise_plugin_sdk::item::{ItemStack, MaterialId};
        use sunrise_plugin_sdk::player::{MockPlayer, Player as _};
        use sunrise_plugin_sdk::spatial::Location;
        let dir = std::env::temp_dir().join(format!("sunrise-graves-hook-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ok(std::fs::create_dir_all(&dir));
        let world = ok(WorldId::new("world"));
        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        let player = PlayerId::new(12);
        let mut mock = MockPlayer::new(
            player,
            "Alex",
            Location::at(world.clone(), 10.5, 64.0, -3.5),
        );
        ok(mock.inventory_mut().set(
            0,
            Some(ok(ItemStack::new(MaterialId::vanilla("diamond"), 5))),
        ));
        host.server_mut().add_player(mock);
        let mut manager = PluginManager::new();
        let plugin = SunriseGravesPlugin::new();
        let service = plugin.service();
        assert!(manager.register(Box::new(plugin)).is_ok());
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let mut event = PlayerDeathEvent {
            player,
            drops: Vec::new(),
            keep_inventory: false,
            dropped_exp: 0,
            death_message: None,
            cancelled: false,
        };
        ok(dispatch_event(&mut host, &mut event));
        assert!(event.keep_inventory);
        assert!(event.drops.is_empty());
        let graves = service.active_graves(Some(player), 1);
        assert_eq!(graves.len(), 1);
        assert_eq!(graves[0].total_items, 5);
        let mut inv_empty = false;
        host.server_mut().with_player(player, &mut |p| {
            inv_empty = p.inventory().get_contents().iter().all(Option::is_none);
        });
        assert!(inv_empty);
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_contains_no_unlock_keys() {
        let service = GraveService::with_seed(1_000, 44);
        let created = ok(service.create_grave(
            PlayerId::new(9),
            loc("world", 2, 64, 3),
            vec![item("netherite_sword", 1)],
            0,
        ));
        let json = service.panel_snapshot_json();
        assert!(!json.contains(&created.unlock_key));
        assert!(!json.contains("key"));
        let value: serde_json::Value = ok(serde_json::from_str(&json));
        assert_eq!(value["plugin"], PLUGIN_NAME);
        assert_eq!(value["active_graves"], 1);
        let _ = format!("{:?}", service.panel_descriptor());

        let dir =
            std::env::temp_dir().join(format!("sunrise-graves-lifecycle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        let mut manager = PluginManager::new();
        assert!(
            manager
                .register(Box::new(SunriseGravesPlugin::new()))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
