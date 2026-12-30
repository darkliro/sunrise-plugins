#![forbid(unsafe_code)]
//! `sunrise-chestshop`: player-to-player chest shops with stock, protection and tax.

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
use sunrise_plugin_sdk::events::inventory::InventoryMoveItemEvent;
use sunrise_plugin_sdk::events::player::PlayerJoinEvent;
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::inventory::{Inventory, InventoryHolder};
use sunrise_plugin_sdk::item::{ItemStack, MaterialId};
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext, ServerContext};
use sunrise_plugin_sdk::world_services::EconomyProvider;

mod placeholders;
mod storage;
use crate::storage::{atomic_write, confined_read_path, confined_write_path};

pub const PLUGIN_NAME: &str = "sunrise-chestshop";
pub const ADMIN_PERMISSION: &str = "sunrise.chestshop.admin";
pub const STATE_FILE: &str = "chestshop-state.json";
const STATE_VERSION: u32 = 1;
pub const SHOPS_PREFIX: &str = "[ChestShop]";
pub const DEFAULT_TAX_PERCENT: u64 = 5;
pub const MAX_TAX_PERCENT: u64 = 100;
pub const MAX_PRICE: u64 = 1_000_000_000;
pub const MAX_STACK: u32 = 64;
pub const MAX_STOCK: u32 = 576;
pub const MAX_ITEM_LEN: usize = 64;
pub const ADMIN_SHOP_OWNER: u128 = 0;
pub const MAX_NOTIFICATIONS_PER_PLAYER: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ShopLocation {
    pub world: String,
    pub x: i32,
    pub y: i32,
    pub z: i32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shop {
    pub id: u64,
    pub owner: PlayerId,
    pub item: String,
    pub buy_price: u64,
    pub sell_price: u64,
    pub stock: u32,
    pub location: ShopLocation,
    #[serde(default)]
    pub admin: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TradeReceipt {
    pub shop_id: u64,
    pub actor: PlayerId,
    pub owner: PlayerId,
    pub item: String,
    pub quantity: u32,
    pub gross: u64,
    pub tax: u64,
    pub commission: u64,
    pub net: u64,
    pub stock_after: u32,
    pub admin: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShopNotification {
    pub player: PlayerId,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShopError {
    InvalidItem,
    InvalidPrice,
    InvalidQuantity,
    InvalidStock,
    InvalidLocation,
    LocationTaken,
    UnknownShop,
    NotOwner,
    OwnerCannotTrade,
    InsufficientStock,
    ShopFull,
    TaxTooHigh,
    PaymentFailed,
    InventoryFull,
    InsufficientItems,
}

impl fmt::Display for ShopError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidItem => f.write_str("item name must be 1-64 printable characters"),
            Self::InvalidPrice => {
                f.write_str("buy and sell prices must be positive and within range")
            }
            Self::InvalidQuantity => f.write_str("quantity must be greater than zero"),
            Self::InvalidStock => f.write_str("stock must be between 1 and 576"),
            Self::InvalidLocation => f.write_str("shop world must not be empty"),
            Self::LocationTaken => f.write_str("a shop already exists at that location"),
            Self::UnknownShop => f.write_str("shop was not found"),
            Self::NotOwner => f.write_str("only the shop owner can do that"),
            Self::OwnerCannotTrade => f.write_str("shop owners cannot trade with their own shop"),
            Self::InsufficientStock => f.write_str("shop does not have enough stock"),
            Self::ShopFull => f.write_str("shop stock limit reached"),
            Self::TaxTooHigh => f.write_str("tax percentage must be between 0 and 100"),
            Self::PaymentFailed => f.write_str("economy payment could not be completed"),
            Self::InventoryFull => f.write_str("player inventory cannot hold that many items"),
            Self::InsufficientItems => {
                f.write_str("player inventory does not contain enough items")
            }
        }
    }
}

impl std::error::Error for ShopError {}

impl ShopLocation {
    #[must_use]
    pub fn is_valid(&self) -> bool {
        !self.world.trim().is_empty() && self.world.len() <= 64
    }
}

fn valid_item(item: &str) -> bool {
    let trimmed = item.trim();
    !trimmed.is_empty() && trimmed.len() <= MAX_ITEM_LEN && !trimmed.chars().any(char::is_control)
}

struct ShopState {
    shops: BTreeMap<u64, Shop>,
    next_id: u64,
    tax_percent: u64,
    commission_percent: u64,
    total_transactions: u64,
    units_transacted: u64,
    total_gross: u64,
    total_tax: u64,
    total_commission: u64,
    vault_trades: u64,
    vault_failures: u64,
    notifications: BTreeMap<PlayerId, Vec<String>>,
    revision: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    shops: Vec<Shop>,
    #[serde(default)]
    next_id: u64,
    #[serde(default)]
    tax_percent: u64,
    #[serde(default)]
    commission_percent: u64,
    #[serde(default)]
    total_transactions: u64,
    #[serde(default)]
    units_transacted: u64,
    #[serde(default)]
    total_gross: u64,
    #[serde(default)]
    total_tax: u64,
    #[serde(default)]
    total_commission: u64,
    #[serde(default)]
    vault_trades: u64,
    #[serde(default)]
    vault_failures: u64,
    #[serde(default)]
    notifications: BTreeMap<PlayerId, Vec<String>>,
}

pub struct ShopService {
    state: Mutex<ShopState>,
    data_dir: Mutex<Option<PathBuf>>,
    write_lock: Arc<Mutex<()>>,
    last_written_revision: Arc<Mutex<u64>>,
}

impl ShopService {
    #[must_use]
    pub fn new() -> Self {
        Self::with_tax_percent(DEFAULT_TAX_PERCENT)
    }

    #[must_use]
    pub fn with_tax_percent(tax_percent: u64) -> Self {
        Self {
            state: Mutex::new(ShopState {
                shops: BTreeMap::new(),
                next_id: 1,
                tax_percent: tax_percent.min(MAX_TAX_PERCENT),
                commission_percent: 0,
                total_transactions: 0,
                units_transacted: 0,
                total_gross: 0,
                total_tax: 0,
                total_commission: 0,
                vault_trades: 0,
                vault_failures: 0,
                notifications: BTreeMap::new(),
                revision: 0,
            }),
            data_dir: Mutex::new(None),
            write_lock: Arc::new(Mutex::new(())),
            last_written_revision: Arc::new(Mutex::new(0)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, ShopState> {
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
            shops: state.shops.values().cloned().collect(),
            next_id: state.next_id,
            tax_percent: state.tax_percent,
            commission_percent: state.commission_percent,
            total_transactions: state.total_transactions,
            units_transacted: state.units_transacted,
            total_gross: state.total_gross,
            total_tax: state.total_tax,
            total_commission: state.total_commission,
            vault_trades: state.vault_trades,
            vault_failures: state.vault_failures,
            notifications: state.notifications.clone(),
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
        state.shops = stored
            .shops
            .into_iter()
            .map(|shop| (shop.id, shop))
            .collect();
        state.next_id = stored.next_id.max(
            state
                .shops
                .keys()
                .copied()
                .max()
                .unwrap_or(0)
                .saturating_add(1),
        );
        state.tax_percent = stored.tax_percent.min(MAX_TAX_PERCENT);
        state.commission_percent = stored.commission_percent.min(MAX_TAX_PERCENT);
        state.total_transactions = stored.total_transactions;
        state.units_transacted = stored.units_transacted;
        state.total_gross = stored.total_gross;
        state.total_tax = stored.total_tax;
        state.total_commission = stored.total_commission;
        state.vault_trades = stored.vault_trades;
        state.vault_failures = stored.vault_failures;
        state.notifications = stored.notifications;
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

    pub fn set_tax_percent(&self, tax_percent: u64) -> Result<(), ShopError> {
        if tax_percent > MAX_TAX_PERCENT {
            return Err(ShopError::TaxTooHigh);
        }
        let mut state = self.lock();
        state.tax_percent = tax_percent;
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(())
    }

    pub fn set_commission_percent(&self, commission_percent: u64) -> Result<(), ShopError> {
        if commission_percent > MAX_TAX_PERCENT {
            return Err(ShopError::TaxTooHigh);
        }
        let mut state = self.lock();
        state.commission_percent = commission_percent;
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(())
    }

    #[must_use]
    pub fn commission_percent(&self) -> u64 {
        self.lock().commission_percent
    }

    pub fn queue_notification(&self, player: PlayerId, message: &str) {
        let mut state = self.lock();
        let entry = state.notifications.entry(player).or_default();
        if entry.len() >= MAX_NOTIFICATIONS_PER_PLAYER {
            entry.remove(0);
        }
        entry.push(message.to_owned());
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
    }

    pub fn take_notifications(&self, player: PlayerId) -> Vec<String> {
        let mut state = self.lock();
        let messages = state.notifications.remove(&player).unwrap_or_default();
        if !messages.is_empty() {
            state.revision = state.revision.saturating_add(1);
        }
        drop(state);
        if !messages.is_empty() {
            self.persist_state_async();
        }
        messages
    }

    #[must_use]
    pub fn pending_notifications(&self, player: PlayerId) -> usize {
        self.lock().notifications.get(&player).map_or(0, Vec::len)
    }

    pub fn create_shop(
        &self,
        owner: PlayerId,
        item: &str,
        buy_price: u64,
        sell_price: u64,
        stock: u32,
        location: ShopLocation,
    ) -> Result<Shop, ShopError> {
        self.create_shop_inner(owner, item, buy_price, sell_price, stock, location, false)
    }

    pub fn validate_draft(
        item: &str,
        buy_price: u64,
        sell_price: u64,
        stock: u32,
        location: &ShopLocation,
    ) -> Result<(), ShopError> {
        if !valid_item(item) {
            return Err(ShopError::InvalidItem);
        }
        if buy_price == 0 || sell_price == 0 || buy_price > MAX_PRICE || sell_price > MAX_PRICE {
            return Err(ShopError::InvalidPrice);
        }
        if stock == 0 || stock > MAX_STOCK {
            return Err(ShopError::InvalidStock);
        }
        if !location.is_valid() {
            return Err(ShopError::InvalidLocation);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn create_shop_inner(
        &self,
        owner: PlayerId,
        item: &str,
        buy_price: u64,
        sell_price: u64,
        stock: u32,
        location: ShopLocation,
        admin: bool,
    ) -> Result<Shop, ShopError> {
        Self::validate_draft(item, buy_price, sell_price, stock, &location)?;
        let mut state = self.lock();
        if state.shops.values().any(|shop| shop.location == location) {
            return Err(ShopError::LocationTaken);
        }
        let id = state.next_id;
        state.next_id = state.next_id.saturating_add(1);
        let shop = Shop {
            id,
            owner,
            item: item.trim().to_owned(),
            buy_price,
            sell_price,
            stock,
            location,
            admin,
        };
        state.shops.insert(id, shop.clone());
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(shop)
    }

    pub fn create_admin_shop_on(
        &self,
        location: ShopLocation,
        item: &str,
        buy_price: u64,
        sell_price: u64,
        stock: u32,
    ) -> Result<Shop, ShopError> {
        self.create_shop_inner(
            PlayerId::new(ADMIN_SHOP_OWNER),
            item,
            buy_price,
            sell_price,
            stock,
            location,
            true,
        )
    }

    #[must_use]
    pub fn admin_shop_count(&self) -> usize {
        self.lock().shops.values().filter(|shop| shop.admin).count()
    }

    pub fn shop_at_or_adjacent(&self, world: &str, x: i32, y: i32, z: i32) -> Option<Shop> {
        self.shop_at(world, x, y, z).or_else(|| {
            [(x + 1, z), (x - 1, z), (x, z + 1), (x, z - 1)]
                .into_iter()
                .find_map(|(nx, nz)| self.shop_at(world, nx, y, nz))
        })
    }

    pub fn remove_shop(&self, actor: PlayerId, id: u64) -> Result<Shop, ShopError> {
        let mut state = self.lock();
        let Some(shop) = state.shops.get(&id) else {
            return Err(ShopError::UnknownShop);
        };
        if shop.owner != actor {
            return Err(ShopError::NotOwner);
        }
        let Some(removed) = state.shops.remove(&id) else {
            return Err(ShopError::UnknownShop);
        };
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(removed)
    }

    pub fn restock(&self, actor: PlayerId, id: u64, quantity: u32) -> Result<Shop, ShopError> {
        if quantity == 0 {
            return Err(ShopError::InvalidQuantity);
        }
        let mut state = self.lock();
        let Some(shop) = state.shops.get_mut(&id) else {
            return Err(ShopError::UnknownShop);
        };
        if shop.owner != actor {
            return Err(ShopError::NotOwner);
        }
        let Some(new_stock) = shop.stock.checked_add(quantity) else {
            return Err(ShopError::ShopFull);
        };
        if new_stock > MAX_STOCK {
            return Err(ShopError::ShopFull);
        }
        shop.stock = new_stock;
        let updated = shop.clone();
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(updated)
    }

    pub fn withdraw_stock(
        &self,
        actor: PlayerId,
        id: u64,
        quantity: u32,
    ) -> Result<Shop, ShopError> {
        if quantity == 0 {
            return Err(ShopError::InvalidQuantity);
        }
        let mut state = self.lock();
        let Some(shop) = state.shops.get_mut(&id) else {
            return Err(ShopError::UnknownShop);
        };
        if shop.owner != actor {
            return Err(ShopError::NotOwner);
        }
        if shop.stock < quantity {
            return Err(ShopError::InsufficientStock);
        }
        shop.stock -= quantity;
        let updated = shop.clone();
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(updated)
    }

    /// Buys `quantity` items from a shop, charging `buy_price` plus tax.
    pub fn buy(&self, buyer: PlayerId, id: u64, quantity: u32) -> Result<TradeReceipt, ShopError> {
        if quantity == 0 {
            return Err(ShopError::InvalidQuantity);
        }
        let mut state = self.lock();
        let tax_percent = state.tax_percent;
        let commission_percent = state.commission_percent;
        let Some(shop) = state.shops.get_mut(&id) else {
            return Err(ShopError::UnknownShop);
        };
        if !shop.admin && shop.owner == buyer {
            return Err(ShopError::OwnerCannotTrade);
        }
        if !shop.admin && shop.stock < quantity {
            return Err(ShopError::InsufficientStock);
        }
        let gross = shop.buy_price.saturating_mul(u64::from(quantity));
        let tax = gross.saturating_mul(tax_percent) / 100;
        let commission = gross.saturating_mul(commission_percent) / 100;
        let net = if shop.admin {
            0
        } else {
            gross.saturating_sub(tax).saturating_sub(commission)
        };
        if !shop.admin {
            shop.stock -= quantity;
        }
        let stock_after = shop.stock;
        let item = shop.item.clone();
        let owner = shop.owner;
        let admin = shop.admin;
        state.total_transactions = state.total_transactions.saturating_add(1);
        state.units_transacted = state.units_transacted.saturating_add(u64::from(quantity));
        state.total_gross = state.total_gross.saturating_add(gross);
        state.total_tax = state.total_tax.saturating_add(tax);
        state.total_commission = state.total_commission.saturating_add(commission);
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(TradeReceipt {
            shop_id: id,
            actor: buyer,
            owner,
            item,
            quantity,
            gross,
            tax,
            commission,
            net,
            stock_after,
            admin,
        })
    }

    /// Sells `quantity` items to a shop at its sell price, with tax withheld.
    pub fn sell(
        &self,
        seller: PlayerId,
        id: u64,
        quantity: u32,
    ) -> Result<TradeReceipt, ShopError> {
        if quantity == 0 {
            return Err(ShopError::InvalidQuantity);
        }
        let mut state = self.lock();
        let tax_percent = state.tax_percent;
        let commission_percent = state.commission_percent;
        let Some(shop) = state.shops.get_mut(&id) else {
            return Err(ShopError::UnknownShop);
        };
        if !shop.admin && shop.owner == seller {
            return Err(ShopError::OwnerCannotTrade);
        }
        if !shop.admin {
            let Some(new_stock) = shop.stock.checked_add(quantity) else {
                return Err(ShopError::ShopFull);
            };
            if new_stock > MAX_STOCK {
                return Err(ShopError::ShopFull);
            }
            shop.stock = new_stock;
        }
        let gross = shop.sell_price.saturating_mul(u64::from(quantity));
        let tax = gross.saturating_mul(tax_percent) / 100;
        let commission = gross.saturating_mul(commission_percent) / 100;
        let net = gross.saturating_sub(tax).saturating_sub(commission);
        let stock_after = shop.stock;
        let item = shop.item.clone();
        let owner = shop.owner;
        let admin = shop.admin;
        state.total_transactions = state.total_transactions.saturating_add(1);
        state.units_transacted = state.units_transacted.saturating_add(u64::from(quantity));
        state.total_gross = state.total_gross.saturating_add(gross);
        state.total_tax = state.total_tax.saturating_add(tax);
        state.total_commission = state.total_commission.saturating_add(commission);
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(TradeReceipt {
            shop_id: id,
            actor: seller,
            owner,
            item,
            quantity,
            gross,
            tax,
            commission,
            net,
            stock_after,
            admin,
        })
    }

    #[must_use]
    pub fn shop(&self, id: u64) -> Option<Shop> {
        self.lock().shops.get(&id).cloned()
    }

    #[must_use]
    pub fn shop_at(&self, world: &str, x: i32, y: i32, z: i32) -> Option<Shop> {
        let state = self.lock();
        state
            .shops
            .values()
            .find(|shop| {
                shop.location.world == world
                    && shop.location.x == x
                    && shop.location.y == y
                    && shop.location.z == z
            })
            .cloned()
    }

    #[must_use]
    pub fn search(&self, query: &str) -> Vec<Shop> {
        let needle = query.trim().to_ascii_lowercase();
        self.lock()
            .shops
            .values()
            .filter(|shop| {
                needle.is_empty()
                    || shop.item.to_ascii_lowercase().contains(&needle)
                    || shop.location.world.to_ascii_lowercase().contains(&needle)
                    || shop.owner.0.to_string().contains(&needle)
            })
            .cloned()
            .collect()
    }

    pub fn record_vault_outcome(&self, success: bool) {
        let mut state = self.lock();
        if success {
            state.vault_trades = state.vault_trades.saturating_add(1);
        } else {
            state.vault_failures = state.vault_failures.saturating_add(1);
        }
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
    }

    pub fn force_remove(&self, id: u64) -> Option<Shop> {
        let mut state = self.lock();
        let removed = state.shops.remove(&id);
        if removed.is_some() {
            state.revision = state.revision.saturating_add(1);
        }
        drop(state);
        if removed.is_some() {
            self.persist_state_async();
        }
        removed
    }

    pub fn remove_shop_at(&self, world: &str, x: i32, y: i32, z: i32) -> Option<Shop> {
        let mut state = self.lock();
        let id = state
            .shops
            .values()
            .find(|shop| {
                shop.location.world == world
                    && shop.location.x == x
                    && shop.location.y == y
                    && shop.location.z == z
            })
            .map(|shop| shop.id)?;
        let removed = state.shops.remove(&id);
        if removed.is_some() {
            state.revision = state.revision.saturating_add(1);
        }
        drop(state);
        if removed.is_some() {
            self.persist_state_async();
        }
        removed
    }

    #[must_use]
    pub fn list_shops(&self) -> Vec<Shop> {
        self.lock().shops.values().cloned().collect()
    }

    #[must_use]
    pub fn tax_percent(&self) -> u64 {
        self.lock().tax_percent
    }

    #[must_use]
    pub fn panel_snapshot(&self) -> ShopPanelSnapshot {
        let state = self.lock();
        let total_stock = state.shops.values().map(|shop| u64::from(shop.stock)).sum();
        ShopPanelSnapshot {
            plugin: PLUGIN_NAME.to_owned(),
            shops: state.shops.len(),
            total_stock,
            total_transactions: state.total_transactions,
            units_transacted: state.units_transacted,
            total_gross: state.total_gross,
            total_tax: state.total_tax,
            total_commission: state.total_commission,
            vault_trades: state.vault_trades,
            vault_failures: state.vault_failures,
            tax_percent: state.tax_percent,
            commission_percent: state.commission_percent,
            admin_shops: state.shops.values().filter(|shop| shop.admin).count(),
            notifications_pending: state.notifications.values().map(Vec::len).sum(),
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
        let state = self.lock();
        let lines: Vec<String> = state
            .shops
            .values()
            .take(10)
            .map(|shop| {
                format!(
                    "#{} {} stock {} buy {} sell {}",
                    shop.id, shop.item, shop.stock, shop.buy_price, shop.sell_price
                )
            })
            .collect();
        PanelDescriptor::new(PLUGIN_NAME, Component::text("Sunrise ChestShop"))
            .with_revision(snapshot.revision)
            .with_widgets(vec![
                PanelWidget::metric("shops", snapshot.shops as f64),
                PanelWidget::metric("total_stock", snapshot.total_stock as f64),
                PanelWidget::metric("transactions", snapshot.total_transactions as f64),
                PanelWidget::metric("total_tax", snapshot.total_tax as f64),
                PanelWidget::metric("total_commission", snapshot.total_commission as f64),
                PanelWidget::metric("tax_percent", snapshot.tax_percent as f64),
                PanelWidget::metric("admin_shops", snapshot.admin_shops as f64),
                PanelWidget::log(lines),
            ])
    }
}

impl Default for ShopService {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ShopPanelSnapshot {
    pub plugin: String,
    pub shops: usize,
    pub total_stock: u64,
    pub total_transactions: u64,
    pub units_transacted: u64,
    pub total_gross: u64,
    pub total_tax: u64,
    pub total_commission: u64,
    pub vault_trades: u64,
    pub vault_failures: u64,
    pub tax_percent: u64,
    pub commission_percent: u64,
    pub admin_shops: usize,
    pub notifications_pending: usize,
    pub revision: u64,
}

pub fn plugin_meta() -> PluginMeta {
    PluginMeta::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION")).with_api_version(ApiVersion::new(8, 0))
}

pub struct SunriseChestShopPlugin {
    meta: PluginMeta,
    service: Arc<ShopService>,
}

impl SunriseChestShopPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self::with_service(Arc::new(ShopService::new()))
    }

    #[must_use]
    pub fn with_service(service: Arc<ShopService>) -> Self {
        Self {
            meta: plugin_meta(),
            service,
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<ShopService> {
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

impl Default for SunriseChestShopPlugin {
    fn default() -> Self {
        Self::new()
    }
}

fn reply(
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
    result: Result<String, ShopError>,
) -> CommandResult {
    match result {
        Ok(message) => {
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Err(err) => {
            let message = format!("{SHOPS_PREFIX} {err}");
            sink.send_message(&message);
            CommandResult::Error(message)
        }
    }
}

fn parse_u64(raw: Option<&String>) -> Option<u64> {
    raw.and_then(|value| value.parse::<u64>().ok())
}

fn parse_u32(raw: Option<&String>) -> Option<u32> {
    raw.and_then(|value| value.parse::<u32>().ok())
}

fn material_for(item: &str) -> Option<MaterialId> {
    MaterialId::parse(item)
        .or_else(|_| MaterialId::minecraft(item))
        .ok()
}

fn can_fit_items(inv: &Inventory, material: &MaterialId, quantity: u32) -> bool {
    let mut probe = inv.clone();
    let mut remaining = quantity;
    while remaining > 0 {
        let chunk = remaining.min(MAX_STACK);
        let Ok(stack) = ItemStack::new(material.clone(), u8::try_from(chunk).unwrap_or(64)) else {
            return false;
        };
        if probe.add_item(stack, 64).is_some() {
            return false;
        }
        remaining -= chunk;
    }
    true
}

fn deliver_items(
    server: &mut dyn ServerContext,
    player: PlayerId,
    material: &MaterialId,
    quantity: u32,
) -> bool {
    let mut ok = false;
    server.with_player(player, &mut |target| {
        let mut remaining = quantity;
        let mut all_fit = true;
        while remaining > 0 {
            let chunk = remaining.min(MAX_STACK);
            let Ok(stack) = ItemStack::new(material.clone(), u8::try_from(chunk).unwrap_or(64))
            else {
                all_fit = false;
                break;
            };
            let leftover = target.inventory_mut().add_item(stack, 64);
            let moved = leftover.map_or(chunk, |left| chunk.saturating_sub(u32::from(left.amount)));
            remaining = remaining.saturating_sub(moved);
            if remaining > 0 {
                all_fit = false;
                break;
            }
        }
        ok = all_fit;
    });
    ok
}

fn inventory_has(inv: &Inventory, material: &MaterialId, quantity: u32) -> bool {
    let mut probe = inv.clone();
    probe.remove_item(material, quantity) == quantity
}

fn notify_player(
    server: &mut dyn ServerContext,
    service: &ShopService,
    player: PlayerId,
    message: &str,
) {
    let online = server.online_player_ids().contains(&player);
    if online {
        let component = Component::text(message.to_owned());
        server.with_player(player, &mut |target| {
            target.send_component(&component);
        });
    } else {
        service.queue_notification(player, message);
    }
}

fn handle_shop_command(
    service: &ShopService,
    ctx: &CommandContext<'_>,
    server: &mut dyn ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(player) = ctx.actor.player_id() else {
        let message = format!("{SHOPS_PREFIX} Player-only command.");
        sink.send_message(&message);
        return CommandResult::Error(message);
    };
    match ctx.args.first().map(String::as_str) {
        None | Some("list") => {
            let shops = service.list_shops();
            let message = if shops.is_empty() {
                format!("{SHOPS_PREFIX} No shops are open.")
            } else {
                let lines: Vec<String> = shops
                    .iter()
                    .map(|shop| {
                        format!(
                            "#{} {} stock {} buy {} sell {}",
                            shop.id, shop.item, shop.stock, shop.buy_price, shop.sell_price
                        )
                    })
                    .collect();
                format!("{SHOPS_PREFIX} {}", lines.join(" | "))
            };
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some("search") => {
            let query = ctx.args.get(1).map_or("", String::as_str);
            let shops = service.search(query);
            let message = if shops.is_empty() {
                format!("{SHOPS_PREFIX} No shops match '{query}'.")
            } else {
                let lines: Vec<String> = shops
                    .iter()
                    .take(20)
                    .map(|shop| format!("#{} {} stock {}", shop.id, shop.item, shop.stock))
                    .collect();
                format!("{SHOPS_PREFIX} {}", lines.join(" | "))
            };
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some("info") => {
            let Some(id) = parse_u64(ctx.args.get(1)) else {
                return CommandResult::Usage("/shop info <id>".to_owned());
            };
            match service.shop(id) {
                Some(shop) => reply(
                    sink,
                    Ok(format!(
                        "{SHOPS_PREFIX} #{} {} stock {} buy {} sell {} @ {} {} {} {}",
                        shop.id,
                        shop.item,
                        shop.stock,
                        shop.buy_price,
                        shop.sell_price,
                        shop.location.world,
                        shop.location.x,
                        shop.location.y,
                        shop.location.z
                    )),
                ),
                None => reply(sink, Err(ShopError::UnknownShop)),
            }
        }
        Some("buy") => {
            let (Some(id), Some(quantity)) =
                (parse_u64(ctx.args.get(1)), parse_u32(ctx.args.get(2)))
            else {
                return CommandResult::Usage("/shop buy <id> <qty>".to_owned());
            };
            let Some(shop) = service.shop(id) else {
                return reply(sink, Err::<String, _>(ShopError::UnknownShop));
            };
            let Some(material) = material_for(&shop.item) else {
                return reply(sink, Err::<String, _>(ShopError::InvalidItem));
            };
            let Some(provider) = server.services().get::<Arc<dyn EconomyProvider>>() else {
                service.record_vault_outcome(false);
                return reply(sink, Err::<String, _>(ShopError::PaymentFailed));
            };
            if !shop.admin && shop.owner == player {
                return reply(sink, Err::<String, _>(ShopError::OwnerCannotTrade));
            }
            if !shop.admin && shop.stock < quantity {
                if shop.stock == 0 {
                    let message = format!(
                        "{SHOPS_PREFIX} Your shop #{} ({}) is out of stock.",
                        shop.id, shop.item
                    );
                    notify_player(server, service, shop.owner, &message);
                }
                return reply(sink, Err::<String, _>(ShopError::InsufficientStock));
            }
            let gross = shop.buy_price.saturating_mul(u64::from(quantity));
            if provider.withdraw(player, gross as f64).is_err() {
                service.record_vault_outcome(false);
                return reply(sink, Err::<String, _>(ShopError::PaymentFailed));
            }
            let mut fits = false;
            let ok_player = server.with_player(player, &mut |target| {
                fits = can_fit_items(target.inventory(), &material, quantity);
            });
            if !ok_player || !fits {
                let _ = provider.deposit(player, gross as f64);
                service.record_vault_outcome(false);
                return reply(sink, Err::<String, _>(ShopError::InventoryFull));
            }
            match service.buy(player, id, quantity) {
                Ok(receipt) => {
                    let delivered = deliver_items(server, player, &material, quantity);
                    if !delivered {
                        let _ = provider.deposit(player, receipt.gross as f64);
                        service.record_vault_outcome(false);
                        return reply(sink, Err::<String, _>(ShopError::InventoryFull));
                    }
                    if !receipt.admin
                        && receipt.net > 0
                        && provider.deposit(shop.owner, receipt.net as f64).is_err()
                    {
                        let _ = provider.deposit(player, receipt.gross as f64);
                        service.record_vault_outcome(false);
                        return reply(sink, Err::<String, _>(ShopError::PaymentFailed));
                    }
                    service.record_vault_outcome(true);
                    if !receipt.admin {
                        let message = format!(
                            "{SHOPS_PREFIX} {} bought {} x{} from shop #{} for {} coins (net {}).",
                            player.0,
                            receipt.item,
                            receipt.quantity,
                            receipt.shop_id,
                            receipt.gross,
                            receipt.net
                        );
                        notify_player(server, service, shop.owner, &message);
                        if receipt.stock_after == 0 {
                            let rupture = format!(
                                "{SHOPS_PREFIX} Your shop #{} ({}) is now out of stock.",
                                receipt.shop_id, receipt.item
                            );
                            notify_player(server, service, shop.owner, &rupture);
                        }
                    }
                    reply(
                        sink,
                        Ok(format!(
                            "{SHOPS_PREFIX} Bought {} {} for {} (tax {}, commission {}, net {} paid to owner).",
                            receipt.quantity,
                            receipt.item,
                            receipt.gross,
                            receipt.tax,
                            receipt.commission,
                            receipt.net
                        )),
                    )
                }
                Err(err) => {
                    let _ = provider.deposit(player, gross as f64);
                    service.record_vault_outcome(false);
                    reply(sink, Err::<String, _>(err))
                }
            }
        }
        Some("sell") => {
            let (Some(id), Some(quantity)) =
                (parse_u64(ctx.args.get(1)), parse_u32(ctx.args.get(2)))
            else {
                return CommandResult::Usage("/shop sell <id> <qty>".to_owned());
            };
            let Some(shop) = service.shop(id) else {
                return reply(sink, Err::<String, _>(ShopError::UnknownShop));
            };
            let Some(material) = material_for(&shop.item) else {
                return reply(sink, Err::<String, _>(ShopError::InvalidItem));
            };
            let Some(provider) = server.services().get::<Arc<dyn EconomyProvider>>() else {
                service.record_vault_outcome(false);
                return reply(sink, Err::<String, _>(ShopError::PaymentFailed));
            };
            if !shop.admin && shop.owner == player {
                return reply(sink, Err::<String, _>(ShopError::OwnerCannotTrade));
            }
            let mut has = false;
            let ok_player = server.with_player(player, &mut |target| {
                has = inventory_has(target.inventory(), &material, quantity);
            });
            if !ok_player || !has {
                return reply(sink, Err::<String, _>(ShopError::InsufficientItems));
            }
            server.with_player(player, &mut |target| {
                let _ = target.inventory_mut().remove_item(&material, quantity);
            });
            match service.sell(player, id, quantity) {
                Ok(receipt) => {
                    if provider.deposit(player, receipt.net as f64).is_err() {
                        let _ = deliver_items(server, player, &material, quantity);
                        service.record_vault_outcome(false);
                        return reply(sink, Err::<String, _>(ShopError::PaymentFailed));
                    }
                    service.record_vault_outcome(true);
                    if !receipt.admin {
                        let message = format!(
                            "{SHOPS_PREFIX} {} sold {} x{} to shop #{} for {} coins (net {}).",
                            player.0,
                            receipt.item,
                            receipt.quantity,
                            receipt.shop_id,
                            receipt.gross,
                            receipt.net
                        );
                        notify_player(server, service, shop.owner, &message);
                    }
                    reply(
                        sink,
                        Ok(format!(
                            "{SHOPS_PREFIX} Sold {} {} for {} (tax {}, commission {}, net {}).",
                            receipt.quantity,
                            receipt.item,
                            receipt.gross,
                            receipt.tax,
                            receipt.commission,
                            receipt.net
                        )),
                    )
                }
                Err(err) => {
                    let _ = deliver_items(server, player, &material, quantity);
                    service.record_vault_outcome(false);
                    reply(sink, Err::<String, _>(err))
                }
            }
        }
        Some("remove") => {
            let Some(id) = parse_u64(ctx.args.get(1)) else {
                return CommandResult::Usage("/shop remove <id>".to_owned());
            };
            reply(
                sink,
                service.remove_shop(player, id).map(|shop| {
                    format!("{SHOPS_PREFIX} Removed shop #{} ({}).", shop.id, shop.item)
                }),
            )
        }
        Some("restock") => {
            let (Some(id), Some(quantity)) =
                (parse_u64(ctx.args.get(1)), parse_u32(ctx.args.get(2)))
            else {
                return CommandResult::Usage("/shop restock <id> <qty>".to_owned());
            };
            reply(
                sink,
                service.restock(player, id, quantity).map(|shop| {
                    format!(
                        "{SHOPS_PREFIX} Shop #{} stock is now {}.",
                        shop.id, shop.stock
                    )
                }),
            )
        }
        Some("withdraw") => {
            let (Some(id), Some(quantity)) =
                (parse_u64(ctx.args.get(1)), parse_u32(ctx.args.get(2)))
            else {
                return CommandResult::Usage("/shop withdraw <id> <qty>".to_owned());
            };
            reply(
                sink,
                service.withdraw_stock(player, id, quantity).map(|shop| {
                    format!(
                        "{SHOPS_PREFIX} Shop #{} stock is now {}.",
                        shop.id, shop.stock
                    )
                }),
            )
        }
        Some("create") => {
            let item = ctx.args.get(1).map(String::as_str);
            let buy_price = parse_u64(ctx.args.get(2));
            let sell_price = parse_u64(ctx.args.get(3));
            let stock = parse_u32(ctx.args.get(4));
            let x = ctx.args.get(5).and_then(|value| value.parse::<i32>().ok());
            let y = ctx.args.get(6).and_then(|value| value.parse::<i32>().ok());
            let z = ctx.args.get(7).and_then(|value| value.parse::<i32>().ok());
            let (
                Some(item),
                Some(buy_price),
                Some(sell_price),
                Some(stock),
                Some(x),
                Some(y),
                Some(z),
            ) = (item, buy_price, sell_price, stock, x, y, z)
            else {
                return CommandResult::Usage(
                    "/shop create <item> <buy> <sell> <stock> <x> <y> <z>".to_owned(),
                );
            };
            let world = ctx
                .args
                .get(8)
                .cloned()
                .unwrap_or_else(|| "world".to_owned());
            let location = ShopLocation { world, x, y, z };
            reply(
                sink,
                service
                    .create_shop(player, item, buy_price, sell_price, stock, location)
                    .map(|shop| {
                        format!(
                            "{SHOPS_PREFIX} Created shop #{} for {}.",
                            shop.id, shop.item
                        )
                    }),
            )
        }
        Some(other) => {
            let message = format!("{SHOPS_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&message);
            CommandResult::Usage(message)
        }
    }
}

fn handle_shop_admin_command(
    service: &ShopService,
    ctx: &CommandContext<'_>,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let usage = "/shopadmin <reload|tax|commission|adminshop|search|remove|status>";
    match ctx.args.first().map(String::as_str) {
        Some("reload") => match service.load_state() {
            Ok(loaded) => reply(
                sink,
                Ok(format!(
                    "{SHOPS_PREFIX} State reloaded (loaded={loaded}, shops={}).",
                    service.list_shops().len()
                )),
            ),
            Err(err) => {
                let message = format!("{SHOPS_PREFIX} reload failed: {err}");
                sink.send_message(&message);
                CommandResult::Error(message)
            }
        },
        Some("tax") => {
            let Some(percent) = parse_u64(ctx.args.get(1)) else {
                return CommandResult::Usage("/shopadmin tax <percent>".to_owned());
            };
            reply(
                sink,
                service
                    .set_tax_percent(percent)
                    .map(|()| format!("{SHOPS_PREFIX} Tax set to {percent}%.")),
            )
        }
        Some("commission") => {
            let Some(percent) = parse_u64(ctx.args.get(1)) else {
                return CommandResult::Usage("/shopadmin commission <percent>".to_owned());
            };
            reply(
                sink,
                service
                    .set_commission_percent(percent)
                    .map(|()| format!("{SHOPS_PREFIX} Commission set to {percent}%.")),
            )
        }
        Some("adminshop") => {
            let (Some(item), Some(buy), Some(sell), Some(stock), Some(x), Some(y), Some(z)) = (
                ctx.args.get(1).map(String::as_str),
                parse_u64(ctx.args.get(2)),
                parse_u64(ctx.args.get(3)),
                parse_u32(ctx.args.get(4)),
                ctx.args.get(5).and_then(|raw| raw.parse::<i32>().ok()),
                ctx.args.get(6).and_then(|raw| raw.parse::<i32>().ok()),
                ctx.args.get(7).and_then(|raw| raw.parse::<i32>().ok()),
            ) else {
                return CommandResult::Usage(
                    "/shopadmin adminshop <item> <buy> <sell> <stock> <x> <y> <z> [world]"
                        .to_owned(),
                );
            };
            let world = ctx
                .args
                .get(8)
                .cloned()
                .unwrap_or_else(|| "world".to_owned());
            let location = ShopLocation { world, x, y, z };
            reply(
                sink,
                service
                    .create_admin_shop_on(location, item, buy, sell, stock)
                    .map(|shop| {
                        format!(
                            "{SHOPS_PREFIX} Created admin shop #{} for {}.",
                            shop.id, shop.item
                        )
                    }),
            )
        }
        Some("search") => {
            let query = ctx.args.get(1).map_or("", String::as_str);
            let shops = service.search(query);
            let message = format!("{SHOPS_PREFIX} {} shops match '{query}'.", shops.len());
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some("remove") => {
            let Some(id) = parse_u64(ctx.args.get(1)) else {
                return CommandResult::Usage("/shopadmin remove <id>".to_owned());
            };
            match service.force_remove(id) {
                Some(shop) => reply(
                    sink,
                    Ok(format!(
                        "{SHOPS_PREFIX} Force-removed shop #{} ({}).",
                        shop.id, shop.item
                    )),
                ),
                None => reply(sink, Err::<String, _>(ShopError::UnknownShop)),
            }
        }
        Some("status") | None => {
            let snapshot = service.panel_snapshot();
            let message = format!(
                "{SHOPS_PREFIX} shops={} admin_shops={} transactions={} tax={}% commission={}% vault_trades={} vault_failures={}",
                snapshot.shops,
                snapshot.admin_shops,
                snapshot.total_transactions,
                snapshot.tax_percent,
                snapshot.commission_percent,
                snapshot.vault_trades,
                snapshot.vault_failures
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some(other) => {
            let message = format!("{SHOPS_PREFIX} Unknown subcommand '{other}'. Usage: {usage}");
            sink.send_message(&message);
            CommandResult::Usage(message)
        }
    }
}

fn register_events(ctx: &mut PluginContext<'_>, service: Arc<ShopService>) {
    let break_service = Arc::clone(&service);
    ctx.subscribe::<BlockBreakEvent>(EventPriority::Normal, move |event, _server| {
        if event.cancelled {
            return;
        }
        let world = event.world.as_str().to_owned();
        if let Some(shop) =
            break_service.shop_at_or_adjacent(&world, event.pos.x, event.pos.y, event.pos.z)
        {
            let exact = break_service
                .shop_at(&world, event.pos.x, event.pos.y, event.pos.z)
                .is_some();
            if shop.owner == event.player || shop.admin {
                if exact {
                    let _ =
                        break_service.remove_shop_at(&world, event.pos.x, event.pos.y, event.pos.z);
                }
            } else {
                event.cancelled = true;
            }
        }
    });
    let place_service = Arc::clone(&service);
    ctx.subscribe::<BlockPlaceEvent>(EventPriority::Normal, move |event, _server| {
        if event.cancelled {
            return;
        }
        let world = event.world.as_str();
        if place_service
            .shop_at_or_adjacent(world, event.pos.x, event.pos.y, event.pos.z)
            .is_some()
        {
            event.cancelled = true;
        }
    });
    let move_service = Arc::clone(&service);
    ctx.subscribe::<InventoryMoveItemEvent>(EventPriority::Normal, move |event, _server| {
        if event.cancelled {
            return;
        }
        let blocked = |holder: &Option<InventoryHolder>| -> bool {
            let Some(InventoryHolder::Block { world, pos }) = holder else {
                return false;
            };
            move_service
                .shop_at_or_adjacent(world.as_str(), pos.x, pos.y, pos.z)
                .is_some()
        };
        if blocked(&event.source_holder) || blocked(&event.destination_holder) {
            event.cancelled = true;
        }
    });
    let join_service = Arc::clone(&service);
    ctx.subscribe::<PlayerJoinEvent>(EventPriority::Normal, move |event, server| {
        for message in join_service.take_notifications(event.player) {
            let component = Component::text(message);
            server.with_player(event.player, &mut |target| {
                target.send_component(&component);
            });
        }
    });
}

fn register_commands(ctx: &mut PluginContext<'_>, service: Arc<ShopService>) -> SdkResult<()> {
    let command_service = Arc::clone(&service);
    ctx.register_command(
        CommandSpec::new("shop")
            .description("Browse and trade at player chest shops")
            .usage("/shop <list|search|info|buy|sell|remove|restock|withdraw|create>")
            .subcommand(CommandSpec::new("list"))
            .subcommand(CommandSpec::new("search").arg(ArgSpec::required("query")))
            .subcommand(CommandSpec::new("info").arg(ArgSpec::required("id")))
            .subcommand(
                CommandSpec::new("buy")
                    .arg(ArgSpec::required("id"))
                    .arg(ArgSpec::required("qty")),
            )
            .subcommand(
                CommandSpec::new("sell")
                    .arg(ArgSpec::required("id"))
                    .arg(ArgSpec::required("qty")),
            )
            .subcommand(CommandSpec::new("remove").arg(ArgSpec::required("id")))
            .subcommand(
                CommandSpec::new("restock")
                    .arg(ArgSpec::required("id"))
                    .arg(ArgSpec::required("qty")),
            )
            .subcommand(
                CommandSpec::new("withdraw")
                    .arg(ArgSpec::required("id"))
                    .arg(ArgSpec::required("qty")),
            )
            .subcommand(
                CommandSpec::new("create")
                    .arg(ArgSpec::required("item"))
                    .arg(ArgSpec::required("buy"))
                    .arg(ArgSpec::required("sell"))
                    .arg(ArgSpec::required("stock"))
                    .arg(ArgSpec::required("x"))
                    .arg(ArgSpec::required("y"))
                    .arg(ArgSpec::required("z"))
                    .arg(ArgSpec::optional("world")),
            ),
        Box::new(move |command_ctx, server, sink| {
            handle_shop_command(&command_service, command_ctx, server, sink)
        }),
    )?;
    let admin_service = Arc::clone(&service);
    ctx.register_command(
        CommandSpec::new("shopadmin")
            .permission(ADMIN_PERMISSION)
            .description("Manage chest shops and inspect status")
            .usage("/shopadmin <reload|tax|commission|adminshop|search|remove|status>")
            .subcommand(CommandSpec::new("reload"))
            .subcommand(CommandSpec::new("tax").arg(ArgSpec::required("percent")))
            .subcommand(CommandSpec::new("commission").arg(ArgSpec::required("percent")))
            .subcommand(
                CommandSpec::new("adminshop")
                    .arg(ArgSpec::required("item"))
                    .arg(ArgSpec::required("buy"))
                    .arg(ArgSpec::required("sell"))
                    .arg(ArgSpec::required("stock"))
                    .arg(ArgSpec::required("x"))
                    .arg(ArgSpec::required("y"))
                    .arg(ArgSpec::required("z"))
                    .arg(ArgSpec::optional("world")),
            )
            .subcommand(CommandSpec::new("search").arg(ArgSpec::required("query")))
            .subcommand(CommandSpec::new("remove").arg(ArgSpec::required("id")))
            .subcommand(CommandSpec::new("status")),
        Box::new(move |command_ctx, _server, sink| {
            handle_shop_admin_command(&admin_service, command_ctx, sink)
        }),
    )?;
    Ok(())
}

impl Plugin for SunriseChestShopPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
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

    fn location(x: i32) -> ShopLocation {
        ShopLocation {
            world: "world".to_owned(),
            x,
            y: 64,
            z: 0,
        }
    }

    #[test]
    fn create_and_validate_shop() {
        let service = ShopService::new();
        let owner = PlayerId::new(1);
        assert_eq!(
            service.create_shop(owner, "", 10, 5, 10, location(0)),
            Err(ShopError::InvalidItem)
        );
        assert_eq!(
            service.create_shop(owner, "diamond", 0, 5, 10, location(0)),
            Err(ShopError::InvalidPrice)
        );
        assert_eq!(
            service.create_shop(owner, "diamond", 10, 5, 0, location(0)),
            Err(ShopError::InvalidStock)
        );
        let shop = ok(service.create_shop(owner, "diamond", 100, 40, 20, location(0)));
        assert_eq!(shop.id, 1);
        assert_eq!(
            service.create_shop(owner, "iron", 10, 5, 10, location(0)),
            Err(ShopError::LocationTaken)
        );
        assert_eq!(service.list_shops().len(), 1);
    }

    #[test]
    fn buy_sell_tax_and_owner_protection() {
        let service = ShopService::with_tax_percent(10);
        let owner = PlayerId::new(1);
        let buyer = PlayerId::new(2);
        let shop = ok(service.create_shop(owner, "diamond", 100, 40, 20, location(0)));

        assert_eq!(
            service.buy(owner, shop.id, 1),
            Err(ShopError::OwnerCannotTrade)
        );
        let receipt = ok(service.buy(buyer, shop.id, 3));
        assert_eq!(receipt.gross, 300);
        assert_eq!(receipt.tax, 30);
        assert_eq!(receipt.net, 270);
        assert_eq!(receipt.stock_after, 17);

        assert_eq!(
            service.buy(buyer, shop.id, 18),
            Err(ShopError::InsufficientStock)
        );
        let sale = ok(service.sell(buyer, shop.id, 2));
        assert_eq!(sale.gross, 80);
        assert_eq!(sale.tax, 8);
        assert_eq!(sale.net, 72);
        assert_eq!(sale.stock_after, 19);

        assert_eq!(service.restock(buyer, shop.id, 1), Err(ShopError::NotOwner));
        assert_eq!(
            service.withdraw_stock(buyer, shop.id, 1),
            Err(ShopError::NotOwner)
        );
        assert_eq!(
            service.remove_shop(buyer, shop.id),
            Err(ShopError::NotOwner)
        );
        ok(service.restock(owner, shop.id, 1));
        assert_eq!(service.shop(shop.id).map(|s| s.stock), Some(20));
        assert_eq!(
            service.restock(owner, shop.id, MAX_STOCK),
            Err(ShopError::ShopFull)
        );
        ok(service.withdraw_stock(owner, shop.id, 5));
        assert_eq!(service.shop(shop.id).map(|s| s.stock), Some(15));
        assert_eq!(service.set_tax_percent(101), Err(ShopError::TaxTooHigh));
        ok(service.remove_shop(owner, shop.id));
        assert_eq!(service.buy(buyer, shop.id, 1), Err(ShopError::UnknownShop));
    }

    #[test]
    fn snapshot_excludes_owner_details_and_tracks_totals() {
        let service = ShopService::with_tax_percent(5);
        let owner = PlayerId::new(4);
        let buyer = PlayerId::new(5);
        let shop = ok(service.create_shop(owner, "gold_ingot", 20, 10, 10, location(3)));
        ok(service.buy(buyer, shop.id, 2));
        let snapshot = service.panel_snapshot();
        assert_eq!(snapshot.plugin, PLUGIN_NAME);
        assert_eq!(snapshot.shops, 1);
        assert_eq!(snapshot.total_stock, 8);
        assert_eq!(snapshot.total_transactions, 1);
        assert_eq!(snapshot.total_gross, 40);
        assert_eq!(snapshot.total_tax, 2);
        let value: serde_json::Value = ok(serde_json::from_str(&service.panel_snapshot_json()));
        assert_eq!(value["plugin"], PLUGIN_NAME);
        assert_eq!(value["shops"], 1);
        assert!(value.get("owner").is_none());
        let _ = format!("{:?}", service.panel_descriptor());
    }

    #[test]
    fn crash_restart_restores_shops_and_vault_totals() {
        let dir =
            std::env::temp_dir().join(format!("sunrise-chestshop-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ok(std::fs::create_dir_all(&dir));
        let service = ShopService::with_tax_percent(8);
        service.set_data_dir(dir.clone());
        let owner = PlayerId::new(1);
        let buyer = PlayerId::new(2);
        let shop = ok(service.create_shop(owner, "diamond", 100, 40, 10, location(4)));
        ok(service.buy(buyer, shop.id, 2));
        service.record_vault_outcome(true);
        ok(service.persist_state());

        let restarted = ShopService::new();
        restarted.set_data_dir(dir.clone());
        assert!(ok(restarted.load_state()));
        assert_eq!(restarted.tax_percent(), 8);
        assert_eq!(restarted.shop(shop.id).map(|s| s.stock), Some(8));
        assert_eq!(restarted.panel_snapshot().total_transactions, 1);
        assert_eq!(restarted.panel_snapshot().vault_trades, 1);
        assert_eq!(restarted.search("diamond").len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn break_and_place_protection_hooks() {
        use sunrise_plugin_sdk::event::dispatch_event;
        use sunrise_plugin_sdk::events::block::{BlockBreakEvent, BlockPlaceEvent};
        use sunrise_plugin_sdk::identity::WorldId;
        use sunrise_plugin_sdk::item::MaterialId;
        use sunrise_plugin_sdk::spatial::BlockPos;
        use sunrise_plugin_sdk::world::BlockState;

        let dir =
            std::env::temp_dir().join(format!("sunrise-chestshop-hook-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ok(std::fs::create_dir_all(&dir));
        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        let mut manager = PluginManager::new();
        let plugin = SunriseChestShopPlugin::new();
        let service = plugin.service();
        assert!(manager.register(Box::new(plugin)).is_ok());
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let owner = PlayerId::new(1);
        let intruder = PlayerId::new(2);
        let shop = ok(service.create_shop(owner, "diamond", 100, 40, 10, location(5)));
        let world = ok(WorldId::new("world"));
        let mut event = BlockBreakEvent {
            pos: BlockPos::new(5, 64, 0),
            world: world.clone(),
            block: BlockState::new(MaterialId::vanilla("chest")),
            player: intruder,
            drop_items: true,
            exp_to_drop: 0,
            cancelled: false,
        };
        ok(dispatch_event(&mut host, &mut event));
        assert!(event.cancelled);
        assert!(service.shop(shop.id).is_some());
        let mut place = BlockPlaceEvent {
            pos: BlockPos::new(5, 64, 0),
            world: world.clone(),
            block: BlockState::new(MaterialId::vanilla("stone")),
            replaced_state: BlockState::new(MaterialId::vanilla("chest")),
            player: owner,
            hand: sunrise_plugin_sdk::entity::EquipmentSlot::Hand,
            cancelled: false,
        };
        ok(dispatch_event(&mut host, &mut place));
        assert!(place.cancelled);
        let mut own_break = BlockBreakEvent {
            pos: BlockPos::new(5, 64, 0),
            world,
            block: BlockState::new(MaterialId::vanilla("chest")),
            player: owner,
            drop_items: true,
            exp_to_drop: 0,
            cancelled: false,
        };
        ok(dispatch_event(&mut host, &mut own_break));
        assert!(!own_break.cancelled);
        assert!(service.shop(shop.id).is_none());
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enable_disable_round_trip() {
        let dir = std::env::temp_dir().join(format!(
            "sunrise-chestshop-roundtrip-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        ok(std::fs::create_dir_all(&dir));
        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        let mut manager = PluginManager::new();
        assert!(
            manager
                .register(Box::new(SunriseChestShopPlugin::new()))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn admin_shop_commission_and_offline_notifications() {
        let service = ShopService::with_tax_percent(10);
        ok(service.set_commission_percent(5));
        let buyer = PlayerId::new(2);
        let admin = ok(service.create_admin_shop_on(location(20), "diamond", 100, 40, 1));
        assert!(admin.admin);
        let receipt = ok(service.buy(buyer, admin.id, 5));
        assert!(receipt.admin);
        assert_eq!(receipt.stock_after, 1);
        assert_eq!(receipt.tax, 50);
        assert_eq!(receipt.commission, 25);
        assert_eq!(receipt.net, 0);
        let sale = ok(service.sell(buyer, admin.id, 2));
        assert_eq!(sale.gross, 80);
        assert_eq!(sale.tax, 8);
        assert_eq!(sale.commission, 4);
        assert_eq!(sale.net, 68);
        assert_eq!(service.admin_shop_count(), 1);

        let owner = PlayerId::new(1);
        let shop = ok(service.create_shop(owner, "dirt", 10, 5, 2, location(21)));
        let bought = ok(service.buy(buyer, shop.id, 2));
        assert_eq!(bought.stock_after, 0);
        service.queue_notification(owner, "sale happened");
        assert_eq!(service.pending_notifications(owner), 1);
        let notifications = service.take_notifications(owner);
        assert_eq!(notifications, vec!["sale happened".to_owned()]);
        assert_eq!(service.panel_snapshot().total_commission, 30);
        assert_eq!(service.panel_snapshot().admin_shops, 1);
    }

    #[test]
    fn hopper_double_chest_protection_and_join_notifications() {
        use sunrise_plugin_sdk::event::{dispatch_event, dispatch_event_observe};
        use sunrise_plugin_sdk::events::block::BlockBreakEvent;
        use sunrise_plugin_sdk::events::inventory::InventoryMoveItemEvent;
        use sunrise_plugin_sdk::events::player::PlayerJoinEvent;
        use sunrise_plugin_sdk::identity::WorldId;
        use sunrise_plugin_sdk::inventory::{InventoryHolder, InventoryKind};
        use sunrise_plugin_sdk::item::{ItemStack as SdkItemStack, MaterialId};
        use sunrise_plugin_sdk::player::MockPlayer;
        use sunrise_plugin_sdk::spatial::{BlockPos, Location};
        use sunrise_plugin_sdk::world::BlockState;

        let dir =
            std::env::temp_dir().join(format!("sunrise-chestshop-hopper-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ok(std::fs::create_dir_all(&dir));
        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        let world = ok(WorldId::new("world"));
        let owner = PlayerId::new(1);
        let intruder = PlayerId::new(2);
        let mock = MockPlayer::new(owner, "Owner", Location::at(world.clone(), 0.0, 64.0, 0.0));
        host.server_mut().add_player(mock);
        let mut manager = PluginManager::new();
        let plugin = SunriseChestShopPlugin::new();
        let service = plugin.service();
        assert!(manager.register(Box::new(plugin)).is_ok());
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let shop = ok(service.create_shop(owner, "diamond", 100, 40, 10, location(5)));
        service.queue_notification(owner, "offline sale notice");
        let mut join = PlayerJoinEvent {
            player: owner,
            join_message: None,
        };
        ok(dispatch_event_observe(&mut host, &mut join));
        assert_eq!(service.pending_notifications(owner), 0);

        let item = ok(SdkItemStack::new(ok(MaterialId::minecraft("diamond")), 1));
        let mut move_event = InventoryMoveItemEvent {
            world: world.clone(),
            source_kind: InventoryKind::Chest(3),
            destination_kind: InventoryKind::Hopper,
            item,
            source_holder: Some(InventoryHolder::Block {
                world: world.clone(),
                pos: BlockPos::new(6, 64, 0),
            }),
            destination_holder: None,
            source_slot: Some(0),
            destination_slot: None,
            cancelled: false,
        };
        ok(dispatch_event(&mut host, &mut move_event));
        assert!(move_event.cancelled);
        let mut adjacent_break = BlockBreakEvent {
            pos: BlockPos::new(6, 64, 0),
            world: world.clone(),
            block: BlockState::new(MaterialId::vanilla("chest")),
            player: intruder,
            drop_items: true,
            exp_to_drop: 0,
            cancelled: false,
        };
        ok(dispatch_event(&mut host, &mut adjacent_break));
        assert!(adjacent_break.cancelled);
        assert!(service.shop(shop.id).is_some());
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
