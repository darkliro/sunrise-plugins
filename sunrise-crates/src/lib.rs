#![forbid(unsafe_code)]
//! `sunrise-crates`: virtual/physical keys, weighted loot crates, preview and history.

use std::collections::{BTreeMap, VecDeque};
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

pub const PLUGIN_NAME: &str = "sunrise-crates";
pub const CRATES_PREFIX: &str = "[Crates]";
pub const MAX_HISTORY: usize = 100;
pub const MAX_ENTRIES_PER_CRATE: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LootEntry {
    pub id: String,
    pub name: String,
    pub weight: u64,
    pub quantity: u32,
    pub rare: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CrateDefinition {
    pub id: String,
    pub name: String,
    pub entries: Vec<LootEntry>,
}

impl CrateDefinition {
    pub fn total_weight(&self) -> u64 {
        self.entries.iter().map(|entry| entry.weight).sum()
    }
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct KeyBalance {
    pub physical_keys: u32,
    pub virtual_keys: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct OpenRecord {
    pub player: PlayerId,
    pub crate_id: String,
    pub key_kind: KeyKind,
    pub reward_id: String,
    pub reward_name: String,
    pub quantity: u32,
    pub rare: bool,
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

struct CrateState {
    crates: BTreeMap<String, CrateDefinition>,
    keys: BTreeMap<PlayerId, KeyBalance>,
    history: VecDeque<OpenRecord>,
    total_opens: u64,
    physical_keys_issued: u64,
    virtual_keys_issued: u64,
    broadcasts_sent: u64,
    revision: u64,
}

pub struct CratesService {
    state: Mutex<CrateState>,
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
                revision: 0,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, CrateState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn register_crate(&self, definition: CrateDefinition) -> Result<(), CrateError> {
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
        let mut state = self.lock();
        if state.crates.contains_key(&definition.id) {
            return Err(CrateError::CrateAlreadyExists);
        }
        state.crates.insert(definition.id.clone(), definition);
        state.revision = state.revision.saturating_add(1);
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

    /// Opens a crate with one key of `kind`; `roll_seed` selects deterministically from the table.
    pub fn open(
        &self,
        player: PlayerId,
        crate_id: &str,
        kind: KeyKind,
        roll_seed: u64,
    ) -> Result<OpenRecord, CrateError> {
        let mut state = self.lock();
        let definition = state
            .crates
            .get(crate_id)
            .ok_or(CrateError::UnknownCrate)?
            .clone();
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

        let total = definition.total_weight();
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
        let Some(entry) = chosen else {
            return Err(CrateError::InvalidLoot);
        };
        if entry.rare {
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
        };
        state.total_opens = state.total_opens.saturating_add(1);
        state.history.push_back(record.clone());
        while state.history.len() > MAX_HISTORY {
            let _ = state.history.pop_front();
        }
        state.revision = state.revision.saturating_add(1);
        Ok(record)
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

fn handle_crate_command(
    service: &CratesService,
    ctx: &CommandContext<'_>,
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
        Some("open") => {
            let (Some(crate_id), Some(raw_kind)) = (ctx.args.get(1), ctx.args.get(2)) else {
                return CommandResult::Usage(
                    "/crate open <crate_id> <virtual|physical>".to_owned(),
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
            let seed = ctx
                .args
                .get(3)
                .and_then(|raw| raw.parse::<u64>().ok())
                .unwrap_or(0);
            match service.open(player, crate_id, kind, seed) {
                Ok(record) => {
                    let message = format!(
                        "{CRATES_PREFIX} Opened {crate_id}: {} x{}",
                        record.reward_name, record.quantity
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
            let usage = format!("{CRATES_PREFIX} Usage: /crate <preview|open>");
            sink.send_message(&usage);
            CommandResult::Usage(usage)
        }
    }
}

impl Plugin for SunriseCratesPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let crates_service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("crate")
                .description("Preview and open loot crates")
                .usage("/crate <preview|open>")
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
                        .arg(ArgSpec::optional("roll_seed")),
                ),
            Box::new(move |command_ctx, _server, sink| {
                handle_crate_command(&crates_service, command_ctx, sink)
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
    use sunrise_plugin_sdk::live_host::LiveServerHost;
    use sunrise_plugin_sdk::manager::{PluginManager, PluginState};

    fn ok<T, E: fmt::Display>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("unexpected error: {err}"),
        }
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
            let record = ok(service.open(player, "common", KeyKind::Virtual, seed));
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
                .open(player, "common", KeyKind::Physical, 1)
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
            ok(service.open(player, "common", KeyKind::Physical, seed as u64));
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
            ok(service.open(player, "common", KeyKind::Physical, seed));
        }
        assert_eq!(
            service
                .open(player, "common", KeyKind::Physical, 1)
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
            ok(service.open(player, "common", KeyKind::Virtual, seed));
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
    fn enable_disable_round_trip() {
        let mut host = LiveServerHost::new();
        let mut manager = PluginManager::new();
        assert!(
            manager
                .register(Box::new(SunriseCratesPlugin::new()))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
    }
}
