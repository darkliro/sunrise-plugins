#![forbid(unsafe_code)]
//! `sunrise-chestshop`: player-to-player chest shops with stock, protection and tax.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::Serialize;
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::error::SdkResult;
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext};

pub const PLUGIN_NAME: &str = "sunrise-chestshop";
pub const SHOPS_PREFIX: &str = "[ChestShop]";
pub const DEFAULT_TAX_PERCENT: u64 = 5;
pub const MAX_TAX_PERCENT: u64 = 100;
pub const MAX_PRICE: u64 = 1_000_000_000;
pub const MAX_STOCK: u32 = 576;
pub const MAX_ITEM_LEN: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct ShopLocation {
    pub world: String,
    pub x: i32,
    pub y: i32,
    pub z: i32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Shop {
    pub id: u64,
    pub owner: PlayerId,
    pub item: String,
    pub buy_price: u64,
    pub sell_price: u64,
    pub stock: u32,
    pub location: ShopLocation,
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
    pub net: u64,
    pub stock_after: u32,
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
    total_transactions: u64,
    units_transacted: u64,
    total_gross: u64,
    total_tax: u64,
    revision: u64,
}

pub struct ShopService {
    state: Mutex<ShopState>,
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
                total_transactions: 0,
                units_transacted: 0,
                total_gross: 0,
                total_tax: 0,
                revision: 0,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, ShopState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set_tax_percent(&self, tax_percent: u64) -> Result<(), ShopError> {
        if tax_percent > MAX_TAX_PERCENT {
            return Err(ShopError::TaxTooHigh);
        }
        let mut state = self.lock();
        state.tax_percent = tax_percent;
        state.revision = state.revision.saturating_add(1);
        Ok(())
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
        };
        state.shops.insert(id, shop.clone());
        state.revision = state.revision.saturating_add(1);
        Ok(shop)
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
        Ok(updated)
    }

    /// Buys `quantity` items from a shop, charging `buy_price` plus tax.
    pub fn buy(&self, buyer: PlayerId, id: u64, quantity: u32) -> Result<TradeReceipt, ShopError> {
        if quantity == 0 {
            return Err(ShopError::InvalidQuantity);
        }
        let mut state = self.lock();
        let tax_percent = state.tax_percent;
        let Some(shop) = state.shops.get_mut(&id) else {
            return Err(ShopError::UnknownShop);
        };
        if shop.owner == buyer {
            return Err(ShopError::OwnerCannotTrade);
        }
        if shop.stock < quantity {
            return Err(ShopError::InsufficientStock);
        }
        let gross = shop.buy_price.saturating_mul(u64::from(quantity));
        let tax = gross.saturating_mul(tax_percent) / 100;
        let net = gross.saturating_sub(tax);
        shop.stock -= quantity;
        let stock_after = shop.stock;
        let item = shop.item.clone();
        let owner = shop.owner;
        state.total_transactions = state.total_transactions.saturating_add(1);
        state.units_transacted = state.units_transacted.saturating_add(u64::from(quantity));
        state.total_gross = state.total_gross.saturating_add(gross);
        state.total_tax = state.total_tax.saturating_add(tax);
        state.revision = state.revision.saturating_add(1);
        Ok(TradeReceipt {
            shop_id: id,
            actor: buyer,
            owner,
            item,
            quantity,
            gross,
            tax,
            net,
            stock_after,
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
        let Some(shop) = state.shops.get_mut(&id) else {
            return Err(ShopError::UnknownShop);
        };
        if shop.owner == seller {
            return Err(ShopError::OwnerCannotTrade);
        }
        let Some(new_stock) = shop.stock.checked_add(quantity) else {
            return Err(ShopError::ShopFull);
        };
        if new_stock > MAX_STOCK {
            return Err(ShopError::ShopFull);
        }
        let gross = shop.sell_price.saturating_mul(u64::from(quantity));
        let tax = gross.saturating_mul(tax_percent) / 100;
        let net = gross.saturating_sub(tax);
        shop.stock = new_stock;
        let stock_after = shop.stock;
        let item = shop.item.clone();
        let owner = shop.owner;
        state.total_transactions = state.total_transactions.saturating_add(1);
        state.units_transacted = state.units_transacted.saturating_add(u64::from(quantity));
        state.total_gross = state.total_gross.saturating_add(gross);
        state.total_tax = state.total_tax.saturating_add(tax);
        state.revision = state.revision.saturating_add(1);
        Ok(TradeReceipt {
            shop_id: id,
            actor: seller,
            owner,
            item,
            quantity,
            gross,
            tax,
            net,
            stock_after,
        })
    }

    #[must_use]
    pub fn shop(&self, id: u64) -> Option<Shop> {
        self.lock().shops.get(&id).cloned()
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
            tax_percent: state.tax_percent,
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
                PanelWidget::metric("tax_percent", snapshot.tax_percent as f64),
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
    pub tax_percent: u64,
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

fn handle_shop_command(
    service: &ShopService,
    ctx: &CommandContext<'_>,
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
            reply(
                sink,
                service.buy(player, id, quantity).map(|receipt| {
                    format!(
                        "{SHOPS_PREFIX} Bought {} {} for {} (tax {}, net {} paid to owner).",
                        receipt.quantity, receipt.item, receipt.gross, receipt.tax, receipt.net
                    )
                }),
            )
        }
        Some("sell") => {
            let (Some(id), Some(quantity)) =
                (parse_u64(ctx.args.get(1)), parse_u32(ctx.args.get(2)))
            else {
                return CommandResult::Usage("/shop sell <id> <qty>".to_owned());
            };
            reply(
                sink,
                service.sell(player, id, quantity).map(|receipt| {
                    format!(
                        "{SHOPS_PREFIX} Sold {} {} for {} (tax {}, net {}).",
                        receipt.quantity, receipt.item, receipt.gross, receipt.tax, receipt.net
                    )
                }),
            )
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
            let location = ShopLocation {
                world: "world".to_owned(),
                x,
                y,
                z,
            };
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

impl Plugin for SunriseChestShopPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("shop")
                .description("Browse and trade at player chest shops")
                .usage("/shop <list|info|buy|sell|remove|restock|withdraw|create>")
                .subcommand(CommandSpec::new("list"))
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
                        .arg(ArgSpec::required("z")),
                ),
            Box::new(move |command_ctx, _server, sink| {
                handle_shop_command(&service, command_ctx, sink)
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
    fn enable_disable_round_trip() {
        let mut host = LiveServerHost::new();
        let mut manager = PluginManager::new();
        assert!(
            manager
                .register(Box::new(SunriseChestShopPlugin::new()))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
    }
}
