#![forbid(unsafe_code)]
//! `sunrise-backpacks`: persistent permission-sized backpacks with item storage and slots.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::error::SdkResult;
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext};

pub const PLUGIN_NAME: &str = "sunrise-backpacks";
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
        }
    }

    fn lock(&self) -> MutexGuard<'_, BackpackState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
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
        Self::set_player_tier_locked(&mut state, player, tier)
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
        if state
            .player_tiers
            .get(&player)
            .is_some_and(|existing| existing != &selected)
        {
            return Self::set_player_tier_locked(&mut state, player, &selected);
        }
        Self::set_player_tier_locked(&mut state, player, &selected)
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
        Ok(view)
    }

    pub fn clear_backpack(&self, player: PlayerId) -> Result<BackpackView, BackpackError> {
        let mut state = self.lock();
        if let Some(backpack) = state.backpacks.get_mut(&player) {
            backpack.slots.fill(None);
            let view = backpack.view(player);
            state.revision = state.revision.saturating_add(1);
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

fn handle_backpacks_command(
    service: &BackpackService,
    ctx: &CommandContext<'_>,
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
                    service.add_item(player, item, quantity).map(|view| {
                        format!(
                            "{BACKPACKS_PREFIX} Stored {} x{}. Used {}/{} slots.",
                            item, quantity, view.used_slots, view.capacity
                        )
                    })
                }
                _ => return CommandResult::Usage("/bp add <item> <qty>".to_owned()),
            }
        }
        Some("remove") => {
            let item = ctx.args.get(1).map(String::as_str);
            let quantity = ctx.args.get(2).and_then(|raw| raw.parse::<u32>().ok());
            match (item, quantity) {
                (Some(item), Some(quantity)) => {
                    service.remove_item(player, item, quantity).map(|view| {
                        format!(
                            "{BACKPACKS_PREFIX} Removed {} x{}. Used {}/{} slots.",
                            item, quantity, view.used_slots, view.capacity
                        )
                    })
                }
                _ => return CommandResult::Usage("/bp remove <item> <qty>".to_owned()),
            }
        }
        Some("clear") => service.clear_backpack(player).map(|view| {
            format!(
                "{BACKPACKS_PREFIX} Cleared backpack ({} slots).",
                view.capacity
            )
        }),
        Some(other) => {
            let message = format!("{BACKPACKS_PREFIX} Unknown subcommand '{other}'.");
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
            let message = format!("{BACKPACKS_PREFIX} {err}");
            sink.send_message(&message);
            CommandResult::Error(message)
        }
    }
}

impl Plugin for SunriseBackpacksPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let service = Arc::clone(&self.service);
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
            Box::new(move |command_ctx, _server, sink| {
                handle_backpacks_command(&service, command_ctx, sink)
            }),
        )?;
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
    fn snapshot_has_no_contents_and_lifecycle() {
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
        let mut manager = PluginManager::new();
        assert!(
            manager
                .register(Box::new(SunriseBackpacksPlugin::new()))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
    }
}
