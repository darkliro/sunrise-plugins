#![forbid(unsafe_code)]
//! `sunrise-skills`: RPG skills with XP curves, levels, and active/passive perks.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::Serialize;
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::error::SdkResult;
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext};

pub const PLUGIN_NAME: &str = "sunrise-skills";
pub const MAX_LEVEL: u32 = 100;
pub const MAX_GRANT_XP: u64 = 10_000;
pub const SKILLS_PREFIX: &str = "[Skills]";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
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
}

impl fmt::Display for SkillError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownSkill => f.write_str("unknown skill"),
            Self::ZeroXp => f.write_str("xp grant must be greater than zero"),
            Self::XpTooLarge => write!(f, "xp grant exceeds {MAX_GRANT_XP} per call"),
        }
    }
}

impl std::error::Error for SkillError {}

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
}

struct SkillsState {
    players: BTreeMap<PlayerId, BTreeMap<Skill, u64>>,
    total_grants: u64,
    level_ups: u64,
    revision: u64,
}

pub struct SkillsService {
    state: Mutex<SkillsState>,
}

impl SkillsService {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(SkillsState {
                players: BTreeMap::new(),
                total_grants: 0,
                level_ups: 0,
                revision: 0,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, SkillsState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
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
        let mut state = self.lock();
        let total_xp = {
            let skills = state.players.entry(player).or_default();
            let total = skills.entry(skill).or_insert(0);
            *total = total.saturating_add(amount);
            *total
        };
        let (old_level, _) = level_from_xp(total_xp.saturating_sub(amount));
        let (new_level, progress) = level_from_xp(total_xp);
        let levels_gained = new_level.saturating_sub(old_level);
        state.total_grants = state.total_grants.saturating_add(1);
        state.level_ups = state.level_ups.saturating_add(u64::from(levels_gained));
        state.revision = state.revision.saturating_add(1);
        Ok(SkillProgress {
            player,
            skill,
            level: new_level,
            xp: total_xp,
            xp_within_level: progress,
            xp_to_next: xp_to_next_level(new_level),
            leveled_up: levels_gained > 0,
            levels_gained,
        })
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
        for skills in state.players.values() {
            for (skill, xp) in skills {
                *per_skill_xp.entry(*skill).or_insert(0) += *xp;
                total_xp = total_xp.saturating_add(*xp);
                let (level, _) = level_from_xp(*xp);
                highest_level = highest_level.max(level);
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
    let progress = service.player_skills(player);
    let summary: Vec<String> = progress
        .skills
        .iter()
        .map(|(skill, entry)| format!("{} lvl {} ({} xp)", skill.name(), entry.level, entry.xp))
        .collect();
    let message = format!(
        "{SKILLS_PREFIX} Total level {} | {}",
        progress.total_level,
        summary.join(", ")
    );
    sink.send_message(&message);
    CommandResult::Ok(Some(message))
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

impl Plugin for SunriseSkillsPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let skills_service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("skills")
                .description("Show your RPG skill levels")
                .usage("/skills"),
            Box::new(move |command_ctx, _server, sink| {
                handle_skills_command(&skills_service, command_ctx, sink)
            }),
        )?;
        let top_service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("mctop")
                .description("Show the skill leaderboard")
                .usage("/mctop [skill]")
                .arg(ArgSpec::optional("skill")),
            Box::new(move |command_ctx, _server, sink| {
                handle_mctop_command(&top_service, command_ctx, sink)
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
    fn enable_disable_round_trip() {
        let mut host = LiveServerHost::new();
        let mut manager = PluginManager::new();
        assert!(
            manager
                .register(Box::new(SunriseSkillsPlugin::new()))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
    }
}
