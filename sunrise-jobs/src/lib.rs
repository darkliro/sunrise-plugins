#![forbid(unsafe_code)]
//! `sunrise-jobs`: jobs with payouts, job levels and anti-farm rate limits.

use std::collections::{BTreeMap, VecDeque};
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

pub const PLUGIN_NAME: &str = "sunrise-jobs";
pub const JOBS_PREFIX: &str = "[Jobs]";
pub const MAX_JOB_LEVEL: u32 = 100;
pub const XP_PER_LEVEL: u64 = 100;
pub const DEFAULT_WINDOW_MS: u64 = 60_000;
pub const DEFAULT_MAX_ACTIONS: usize = 30;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Job {
    Miner,
    Woodcutter,
    Hunter,
    Farmer,
    Builder,
}

impl Job {
    pub const ALL: [Job; 5] = [
        Job::Miner,
        Job::Woodcutter,
        Job::Hunter,
        Job::Farmer,
        Job::Builder,
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Miner => "Miner",
            Self::Woodcutter => "Woodcutter",
            Self::Hunter => "Hunter",
            Self::Farmer => "Farmer",
            Self::Builder => "Builder",
        }
    }

    /// Base payout for one successful job action before level scaling.
    #[must_use]
    pub const fn base_payout(self) -> u64 {
        match self {
            Self::Miner => 15,
            Self::Woodcutter => 12,
            Self::Hunter => 20,
            Self::Farmer => 8,
            Self::Builder => 10,
        }
    }

    #[must_use]
    pub const fn xp_per_action(self) -> u64 {
        match self {
            Self::Miner => 4,
            Self::Woodcutter => 3,
            Self::Hunter => 6,
            Self::Farmer => 2,
            Self::Builder => 3,
        }
    }
}

impl FromStr for Job {
    type Err = JobError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.to_ascii_lowercase().as_str() {
            "miner" | "mining" => Ok(Self::Miner),
            "woodcutter" | "wood" => Ok(Self::Woodcutter),
            "hunter" | "hunting" => Ok(Self::Hunter),
            "farmer" | "farming" => Ok(Self::Farmer),
            "builder" | "building" => Ok(Self::Builder),
            _ => Err(JobError::UnknownJob),
        }
    }
}

impl fmt::Display for Job {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobError {
    UnknownJob,
    NotEmployed,
    AlreadyEmployed,
    RateLimited,
}

impl fmt::Display for JobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownJob => f.write_str("unknown job"),
            Self::NotEmployed => f.write_str("you are not employed in that job"),
            Self::AlreadyEmployed => f.write_str("you already have that job"),
            Self::RateLimited => f.write_str("anti-farm rate limit reached, slow down"),
        }
    }
}

impl std::error::Error for JobError {}

/// Job level derived from accumulated job XP.
#[must_use]
pub const fn job_level(xp: u64) -> u32 {
    let level = 1 + xp / XP_PER_LEVEL;
    if level > MAX_JOB_LEVEL as u64 {
        MAX_JOB_LEVEL
    } else {
        level as u32
    }
}

/// Payout for one action: base payout scaled by +2% per job level.
#[must_use]
pub fn payout_for(job: Job, level: u32) -> u64 {
    let base = job.base_payout();
    let bonus = base * u64::from(level.saturating_sub(1)) * 2 / 100;
    base + bonus
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct JobActionResult {
    pub player: PlayerId,
    pub job: Job,
    pub payout: u64,
    pub xp_gained: u64,
    pub level: u32,
    pub leveled_up: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct EmploymentView {
    pub player: PlayerId,
    pub job: Job,
    pub level: u32,
    pub xp: u64,
}

struct WorkerRecord {
    jobs: BTreeMap<Job, u64>,
    actions: BTreeMap<Job, VecDeque<u64>>,
}

struct JobsState {
    workers: BTreeMap<PlayerId, WorkerRecord>,
    total_payout: u64,
    total_actions: u64,
    rate_limit_hits: u64,
    window_ms: u64,
    max_actions: usize,
    revision: u64,
}

pub struct JobsService {
    state: Mutex<JobsState>,
}

impl JobsService {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(JobsState {
                workers: BTreeMap::new(),
                total_payout: 0,
                total_actions: 0,
                rate_limit_hits: 0,
                window_ms: DEFAULT_WINDOW_MS,
                max_actions: DEFAULT_MAX_ACTIONS,
                revision: 0,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, JobsState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set_rate_limit(&self, max_actions: usize, window_ms: u64) -> Result<(), &'static str> {
        if max_actions == 0 || window_ms == 0 {
            return Err("rate limit and window must be greater than zero");
        }
        let mut state = self.lock();
        state.max_actions = max_actions;
        state.window_ms = window_ms;
        state.revision = state.revision.saturating_add(1);
        Ok(())
    }

    pub fn join(&self, player: PlayerId, job: Job) -> Result<EmploymentView, JobError> {
        let mut state = self.lock();
        let record = state.workers.entry(player).or_insert_with(|| WorkerRecord {
            jobs: BTreeMap::new(),
            actions: BTreeMap::new(),
        });
        if record.jobs.contains_key(&job) {
            return Err(JobError::AlreadyEmployed);
        }
        record.jobs.insert(job, 0);
        state.revision = state.revision.saturating_add(1);
        Ok(EmploymentView {
            player,
            job,
            level: 1,
            xp: 0,
        })
    }

    pub fn leave(&self, player: PlayerId, job: Job) -> Result<(), JobError> {
        let mut state = self.lock();
        let removed = state
            .workers
            .get_mut(&player)
            .is_some_and(|record| record.jobs.remove(&job).is_some());
        if !removed {
            return Err(JobError::NotEmployed);
        }
        state.revision = state.revision.saturating_add(1);
        Ok(())
    }

    /// Performs one job action at `now_ms`, enforcing the anti-farm rate limit.
    pub fn perform_action(
        &self,
        player: PlayerId,
        job: Job,
        now_ms: u64,
    ) -> Result<JobActionResult, JobError> {
        let mut state = self.lock();
        let window_ms = state.window_ms;
        let max_actions = state.max_actions;
        let Some(record) = state.workers.get_mut(&player) else {
            return Err(JobError::NotEmployed);
        };
        if !record.jobs.contains_key(&job) {
            return Err(JobError::NotEmployed);
        }
        let actions = record.actions.entry(job).or_default();
        while actions
            .front()
            .is_some_and(|stamp| now_ms.saturating_sub(*stamp) >= window_ms)
        {
            actions.pop_front();
        }
        if actions.len() >= max_actions {
            state.rate_limit_hits = state.rate_limit_hits.saturating_add(1);
            state.revision = state.revision.saturating_add(1);
            return Err(JobError::RateLimited);
        }
        actions.push_back(now_ms);

        let Some(xp_slot) = record.jobs.get_mut(&job) else {
            return Err(JobError::NotEmployed);
        };
        let old_level = job_level(*xp_slot);
        *xp_slot = xp_slot.saturating_add(job.xp_per_action());
        let level = job_level(*xp_slot);
        let payout = payout_for(job, level);
        state.total_payout = state.total_payout.saturating_add(payout);
        state.total_actions = state.total_actions.saturating_add(1);
        state.revision = state.revision.saturating_add(1);
        Ok(JobActionResult {
            player,
            job,
            payout,
            xp_gained: job.xp_per_action(),
            level,
            leveled_up: level > old_level,
        })
    }

    #[must_use]
    pub fn employment(&self, player: PlayerId) -> Vec<EmploymentView> {
        let state = self.lock();
        state
            .workers
            .get(&player)
            .map(|record| {
                record
                    .jobs
                    .iter()
                    .map(|(job, xp)| EmploymentView {
                        player,
                        job: *job,
                        level: job_level(*xp),
                        xp: *xp,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    #[must_use]
    pub fn job_xp(&self, player: PlayerId, job: Job) -> Option<u64> {
        self.lock()
            .workers
            .get(&player)
            .and_then(|record| record.jobs.get(&job).copied())
    }

    #[must_use]
    pub fn panel_snapshot(&self) -> JobsPanelSnapshot {
        let state = self.lock();
        let mut employed = 0usize;
        let mut top_level = 0u32;
        for record in state.workers.values() {
            employed += record.jobs.len();
            for xp in record.jobs.values() {
                top_level = top_level.max(job_level(*xp));
            }
        }
        JobsPanelSnapshot {
            plugin: PLUGIN_NAME.to_owned(),
            workers: state.workers.len(),
            employed,
            total_actions: state.total_actions,
            total_payout: state.total_payout,
            rate_limit_hits: state.rate_limit_hits,
            top_level,
            max_actions: state.max_actions,
            window_ms: state.window_ms,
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
        let lines: Vec<String> = Job::ALL
            .iter()
            .map(|job| format!("{}: base payout {}", job.name(), job.base_payout()))
            .collect();
        PanelDescriptor::new(PLUGIN_NAME, Component::text("Sunrise Jobs"))
            .with_revision(state.revision)
            .with_widgets(vec![
                PanelWidget::metric("workers", snapshot.workers as f64),
                PanelWidget::metric("employed", snapshot.employed as f64),
                PanelWidget::metric("total_actions", snapshot.total_actions as f64),
                PanelWidget::metric("total_payout", snapshot.total_payout as f64),
                PanelWidget::metric("rate_limit_hits", snapshot.rate_limit_hits as f64),
                PanelWidget::log(lines),
            ])
    }
}

impl Default for JobsService {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct JobsPanelSnapshot {
    pub plugin: String,
    pub workers: usize,
    pub employed: usize,
    pub total_actions: u64,
    pub total_payout: u64,
    pub rate_limit_hits: u64,
    pub top_level: u32,
    pub max_actions: usize,
    pub window_ms: u64,
}

pub fn plugin_meta() -> PluginMeta {
    PluginMeta::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION")).with_api_version(ApiVersion::new(8, 0))
}

pub struct SunriseJobsPlugin {
    meta: PluginMeta,
    service: Arc<JobsService>,
}

impl SunriseJobsPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self::with_service(Arc::new(JobsService::new()))
    }

    #[must_use]
    pub fn with_service(service: Arc<JobsService>) -> Self {
        Self {
            meta: plugin_meta(),
            service,
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<JobsService> {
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

impl Default for SunriseJobsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

fn handle_jobs_command(
    service: &JobsService,
    ctx: &CommandContext<'_>,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(player) = ctx.actor.player_id() else {
        let message = format!("{JOBS_PREFIX} Player-only command.");
        sink.send_message(&message);
        return CommandResult::Error(message);
    };
    match ctx.args.first().map(String::as_str) {
        None | Some("list") => {
            let names: Vec<String> = Job::ALL
                .iter()
                .map(|job| format!("{} ({} coins)", job.name(), job.base_payout()))
                .collect();
            let message = format!("{JOBS_PREFIX} Jobs: {}", names.join(", "));
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some("join") => {
            let Some(raw) = ctx.args.get(1) else {
                return CommandResult::Usage("/jobs join <job>".to_owned());
            };
            let job = match raw.parse::<Job>() {
                Ok(job) => job,
                Err(err) => {
                    let message = format!("{JOBS_PREFIX} {err}");
                    sink.send_message(&message);
                    return CommandResult::Error(message);
                }
            };
            match service.join(player, job) {
                Ok(view) => {
                    let message = format!("{JOBS_PREFIX} Joined {}.", view.job);
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{JOBS_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        Some("leave") => {
            let Some(raw) = ctx.args.get(1) else {
                return CommandResult::Usage("/jobs leave <job>".to_owned());
            };
            let job = match raw.parse::<Job>() {
                Ok(job) => job,
                Err(err) => {
                    let message = format!("{JOBS_PREFIX} {err}");
                    sink.send_message(&message);
                    return CommandResult::Error(message);
                }
            };
            match service.leave(player, job) {
                Ok(()) => {
                    let message = format!("{JOBS_PREFIX} Left {job}.");
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{JOBS_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        Some("stats") => {
            let jobs = service.employment(player);
            let message = if jobs.is_empty() {
                format!("{JOBS_PREFIX} You are not employed in any job.")
            } else {
                let lines: Vec<String> = jobs
                    .iter()
                    .map(|job| format!("{} lvl {} ({} xp)", job.job, job.level, job.xp))
                    .collect();
                format!("{JOBS_PREFIX} Your jobs: {}", lines.join(", "))
            };
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some(other) => {
            let message = format!("{JOBS_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&message);
            CommandResult::Usage(message)
        }
    }
}

impl Plugin for SunriseJobsPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let jobs_service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("jobs")
                .description("View, join and leave jobs")
                .usage("/jobs <list|join|leave|stats>")
                .subcommand(CommandSpec::new("list"))
                .subcommand(CommandSpec::new("join").arg(ArgSpec::required("job")))
                .subcommand(CommandSpec::new("leave").arg(ArgSpec::required("job")))
                .subcommand(CommandSpec::new("stats")),
            Box::new(move |command_ctx, _server, sink| {
                handle_jobs_command(&jobs_service, command_ctx, sink)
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
    fn job_levels_payouts_and_parsing() {
        assert_eq!(job_level(0), 1);
        assert_eq!(job_level(99), 1);
        assert_eq!(job_level(100), 2);
        assert_eq!(job_level(u64::MAX), MAX_JOB_LEVEL);
        assert_eq!(payout_for(Job::Miner, 1), 15);
        assert_eq!(payout_for(Job::Miner, 2), 15);
        assert_eq!(payout_for(Job::Miner, 11), 15 + 15 * 10 * 2 / 100);
        assert_eq!("miner".parse::<Job>(), Ok(Job::Miner));
        assert_eq!("wood".parse::<Job>(), Ok(Job::Woodcutter));
        assert_eq!("nope".parse::<Job>(), Err(JobError::UnknownJob));
    }

    #[test]
    fn join_leave_and_perform_action() {
        let service = JobsService::new();
        let player = PlayerId::new(7);
        assert_eq!(
            service.perform_action(player, Job::Miner, 0),
            Err(JobError::NotEmployed)
        );
        let view = ok(service.join(player, Job::Miner));
        assert_eq!(view.level, 1);
        assert_eq!(
            service.join(player, Job::Miner),
            Err(JobError::AlreadyEmployed)
        );
        ok(service.join(player, Job::Hunter));
        assert_eq!(service.employment(player).len(), 2);

        let result = ok(service.perform_action(player, Job::Miner, 1_000));
        assert_eq!(result.payout, 15);
        assert_eq!(result.xp_gained, 4);
        assert_eq!(result.level, 1);
        assert!(!result.leveled_up);
        assert_eq!(service.job_xp(player, Job::Miner), Some(4));
        for i in 0..24 {
            ok(service.perform_action(player, Job::Miner, 2_000 + i));
        }
        assert_eq!(service.job_xp(player, Job::Miner), Some(100));
        let leveled = ok(service.perform_action(player, Job::Miner, 5_000));
        assert_eq!(leveled.level, 2);
        assert!(!leveled.leveled_up);
        assert_eq!(leveled.payout, 15);
        ok(service.leave(player, Job::Miner));
        assert_eq!(
            service.leave(player, Job::Miner),
            Err(JobError::NotEmployed)
        );
        assert_eq!(
            service.perform_action(player, Job::Miner, 6_000),
            Err(JobError::NotEmployed)
        );
    }

    #[test]
    fn anti_farm_rate_limit_enforced() {
        let service = JobsService::new();
        assert!(service.set_rate_limit(0, 1_000).is_err());
        ok(service.set_rate_limit(3, 10_000));
        let player = PlayerId::new(9);
        ok(service.join(player, Job::Farmer));
        ok(service.perform_action(player, Job::Farmer, 100));
        ok(service.perform_action(player, Job::Farmer, 200));
        ok(service.perform_action(player, Job::Farmer, 300));
        assert_eq!(
            service.perform_action(player, Job::Farmer, 400),
            Err(JobError::RateLimited)
        );
        assert_eq!(service.panel_snapshot().rate_limit_hits, 1);
        ok(service.perform_action(player, Job::Farmer, 10_400));
    }

    #[test]
    fn snapshot_and_descriptor() {
        let service = JobsService::new();
        let player = PlayerId::new(3);
        ok(service.join(player, Job::Builder));
        ok(service.perform_action(player, Job::Builder, 100));
        let snapshot = service.panel_snapshot();
        assert_eq!(snapshot.plugin, PLUGIN_NAME);
        assert_eq!(snapshot.workers, 1);
        assert_eq!(snapshot.employed, 1);
        assert_eq!(snapshot.total_actions, 1);
        assert_eq!(snapshot.total_payout, 10);
        let value: serde_json::Value = ok(serde_json::from_str(&service.panel_snapshot_json()));
        assert_eq!(value["plugin"], PLUGIN_NAME);
        assert_eq!(value["total_payout"], 10);
        let _ = format!("{:?}", service.panel_descriptor());
    }

    #[test]
    fn enable_disable_round_trip() {
        let mut host = LiveServerHost::new();
        let mut manager = PluginManager::new();
        assert!(manager.register(Box::new(SunriseJobsPlugin::new())).is_ok());
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
    }
}
