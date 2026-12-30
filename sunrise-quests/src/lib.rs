#![forbid(unsafe_code)]
//! `sunrise-quests`: daily and weekly quests with per-player progress and rewards.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::error::SdkResult;
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext};

pub const PLUGIN_NAME: &str = "sunrise-quests";
pub const QUESTS_PREFIX: &str = "[Quests]";
pub const DAY_MS: u64 = 86_400_000;
pub const WEEK_MS: u64 = 7 * DAY_MS;
pub const MAX_QUESTS: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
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
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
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
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuestError {
    InvalidDefinition,
    DuplicateQuest,
    TooManyQuests,
    UnknownQuest,
    NotCompleted,
    AlreadyClaimed,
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
        }
    }
}

impl std::error::Error for QuestError {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct ProgressEntry {
    progress: u32,
    completed: bool,
    claimed: bool,
    period_index: u64,
}

struct QuestsState {
    quests: BTreeMap<String, QuestDefinition>,
    progress: BTreeMap<PlayerId, BTreeMap<String, ProgressEntry>>,
    events_recorded: u64,
    completions: u64,
    claims: u64,
    coins_awarded: u64,
    xp_awarded: u64,
    revision: u64,
}

pub struct QuestsService {
    state: Mutex<QuestsState>,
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
                revision: 0,
            }),
            clock,
        }
    }

    fn lock(&self) -> MutexGuard<'_, QuestsState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn now(&self) -> u64 {
        (self.clock)()
    }

    pub fn register_quest(&self, definition: QuestDefinition) -> Result<(), QuestError> {
        let valid_id = !definition.id.is_empty()
            && definition.id.len() <= 32
            && definition
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if !valid_id
            || definition.target.trim().is_empty()
            || definition.amount == 0
            || (definition.reward_coins == 0 && definition.reward_xp == 0)
        {
            return Err(QuestError::InvalidDefinition);
        }
        let mut state = self.lock();
        if state.quests.len() >= MAX_QUESTS {
            return Err(QuestError::TooManyQuests);
        }
        if state.quests.contains_key(&definition.id) {
            return Err(QuestError::DuplicateQuest);
        }
        state.quests.insert(definition.id.clone(), definition);
        state.revision = state.revision.saturating_add(1);
        Ok(())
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

    /// Records one objective event for `player`, advancing matching quests.
    pub fn record_event(
        &self,
        player: PlayerId,
        kind: QuestKind,
        target: &str,
    ) -> Vec<PlayerQuestView> {
        let now_ms = self.now();
        let mut state = self.lock();
        let quests = state.quests.clone();
        let mut entries = state.progress.remove(&player).unwrap_or_default();
        let mut updated = Vec::new();
        for quest in quests.values().filter(|quest| quest.matches(kind, target)) {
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
    }

    #[must_use]
    pub fn quests_for(&self, player: PlayerId) -> Vec<PlayerQuestView> {
        let now_ms = self.now();
        let state = self.lock();
        let entries = state.progress.get(&player);
        state
            .quests
            .values()
            .map(|quest| {
                let existing = entries.and_then(|map| map.get(&quest.id));
                let entry = Self::synced_entry(quest, existing, now_ms);
                view_for(quest, &entry)
            })
            .collect()
    }

    pub fn claim(&self, player: PlayerId, quest_id: &str) -> Result<ClaimReward, QuestError> {
        let now_ms = self.now();
        let mut state = self.lock();
        let quest = state
            .quests
            .get(quest_id)
            .cloned()
            .ok_or(QuestError::UnknownQuest)?;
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
        state.claims = state.claims.saturating_add(1);
        state.coins_awarded = state.coins_awarded.saturating_add(quest.reward_coins);
        state.xp_awarded = state.xp_awarded.saturating_add(quest.reward_xp);
        state.revision = state.revision.saturating_add(1);
        Ok(ClaimReward {
            quest_id: quest.id,
            coins: quest.reward_coins,
            xp: quest.reward_xp,
        })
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

fn handle_quests_command(
    service: &QuestsService,
    ctx: &CommandContext<'_>,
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
        Some(other) => {
            let message = format!("{QUESTS_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&message);
            CommandResult::Usage(message)
        }
    }
}

impl Plugin for SunriseQuestsPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let quests_service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("quests")
                .description("View and claim daily and weekly quests")
                .usage("/quests <list|claim>")
                .subcommand(CommandSpec::new("list"))
                .subcommand(CommandSpec::new("claim").arg(ArgSpec::required("quest_id"))),
            Box::new(move |command_ctx, _server, sink| {
                handle_quests_command(&quests_service, command_ctx, sink)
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
    use std::sync::atomic::{AtomicU64, Ordering};
    use sunrise_plugin_sdk::live_host::LiveServerHost;
    use sunrise_plugin_sdk::manager::{PluginManager, PluginState};

    fn ok<T, E: fmt::Display>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("unexpected error: {err}"),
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
    fn enable_disable_round_trip() {
        let mut host = LiveServerHost::new();
        let mut manager = PluginManager::new();
        assert!(
            manager
                .register(Box::new(SunriseQuestsPlugin::new()))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
    }
}
