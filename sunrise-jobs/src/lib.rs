#![forbid(unsafe_code)]
//! `sunrise-jobs`: jobs with payouts, job levels and anti-farm rate limits.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::brigadier::ArgumentType;
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::config::ConfigStore;
use sunrise_plugin_sdk::error::SdkResult;
use sunrise_plugin_sdk::event::EventPriority;
use sunrise_plugin_sdk::events::block::{BlockBreakEvent, BlockPlaceEvent};
use sunrise_plugin_sdk::events::entity::EntityDamageByEntityEvent;
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext};
use sunrise_plugin_sdk::world_services::EconomyProvider;

pub const PLUGIN_NAME: &str = "sunrise-jobs";
pub const ADMIN_PERMISSION: &str = "sunrise.jobs.admin";
pub const CONFIG_PATH: &str = "jobs.toml";
pub const STATE_FILE: &str = "jobs-state.json";
const STATE_VERSION: u32 = 1;
pub const JOBS_PREFIX: &str = "[Jobs]";
pub const MAX_JOB_LEVEL: u32 = 100;
pub const XP_PER_LEVEL: u64 = 100;
pub const DEFAULT_WINDOW_MS: u64 = 60_000;
pub const DEFAULT_MAX_ACTIONS: usize = 30;

mod storage;
use crate::storage::{atomic_write, confined_read_path, confined_write_path};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct JobsConfig {
    pub window_ms: u64,
    pub max_actions: usize,
    pub payout_multiplier_percent: u64,
    pub vault_payouts: bool,
}

impl Default for JobsConfig {
    fn default() -> Self {
        Self {
            window_ms: DEFAULT_WINDOW_MS,
            max_actions: DEFAULT_MAX_ACTIONS,
            payout_multiplier_percent: 100,
            vault_payouts: true,
        }
    }
}

impl JobsConfig {
    #[must_use]
    pub fn normalized(mut self) -> Self {
        self.window_ms = self.window_ms.clamp(100, 86_400_000);
        self.max_actions = self.max_actions.clamp(1, 10_000);
        self.payout_multiplier_percent = self.payout_multiplier_percent.clamp(1, 1_000);
        self
    }
}

pub fn load_config(store: &dyn ConfigStore) -> SdkResult<JobsConfig> {
    match store.load_raw(CONFIG_PATH)? {
        Some(raw) => toml::from_str::<JobsConfig>(&raw)
            .map(JobsConfig::normalized)
            .map_err(|err| {
                sunrise_plugin_sdk::error::SdkError::ConfigError(format!(
                    "invalid {CONFIG_PATH}: {err}"
                ))
            }),
        None => Ok(JobsConfig::default().normalized()),
    }
}

pub fn save_config(store: &dyn ConfigStore, config: &JobsConfig) -> SdkResult<()> {
    let normalized = config.clone().normalized();
    let raw = toml::to_string(&normalized).map_err(|err| {
        sunrise_plugin_sdk::error::SdkError::ConfigError(format!(
            "failed to render {CONFIG_PATH}: {err}"
        ))
    })?;
    store.save_raw(CONFIG_PATH, &raw)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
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

/// Maps a broken block material key to the job that earns from it.
#[must_use]
pub fn job_for_block(material_key: &str) -> Option<Job> {
    let key = material_key.to_ascii_lowercase();
    if key.ends_with("_log") || key.ends_with("_wood") || key.ends_with("_stem") {
        return Some(Job::Woodcutter);
    }
    if key.contains("ore")
        || matches!(
            key.as_str(),
            "stone"
                | "deepslate"
                | "cobblestone"
                | "andesite"
                | "granite"
                | "diorite"
                | "netherrack"
                | "ancient_debris"
                | "basalt"
                | "tuff"
        )
    {
        return Some(Job::Miner);
    }
    if matches!(
        key.as_str(),
        "wheat"
            | "carrots"
            | "potatoes"
            | "beetroots"
            | "melon"
            | "pumpkin"
            | "sugar_cane"
            | "sweet_berry_bush"
    ) {
        return Some(Job::Farmer);
    }
    None
}

#[must_use]
pub fn system_clock_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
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

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredWorker {
    #[serde(default)]
    jobs: BTreeMap<Job, u64>,
    #[serde(default)]
    actions: BTreeMap<Job, Vec<u64>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    workers: BTreeMap<PlayerId, StoredWorker>,
    #[serde(default)]
    total_payout: u64,
    #[serde(default)]
    total_actions: u64,
    #[serde(default)]
    rate_limit_hits: u64,
    #[serde(default)]
    vault_paid: u64,
    #[serde(default)]
    vault_failures: u64,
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
    vault_paid: u64,
    vault_failures: u64,
    window_ms: u64,
    max_actions: usize,
    payout_multiplier_percent: u64,
    vault_payouts: bool,
    revision: u64,
}

pub struct JobsService {
    state: Mutex<JobsState>,
    data_dir: Mutex<Option<PathBuf>>,
    write_lock: Arc<Mutex<()>>,
    last_written_revision: Arc<Mutex<u64>>,
}

impl JobsService {
    #[must_use]
    pub fn new() -> Self {
        let config = JobsConfig::default();
        Self {
            state: Mutex::new(JobsState {
                workers: BTreeMap::new(),
                total_payout: 0,
                total_actions: 0,
                rate_limit_hits: 0,
                vault_paid: 0,
                vault_failures: 0,
                window_ms: config.window_ms,
                max_actions: config.max_actions,
                payout_multiplier_percent: config.payout_multiplier_percent,
                vault_payouts: config.vault_payouts,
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

    fn lock(&self) -> MutexGuard<'_, JobsState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[must_use]
    pub fn config(&self) -> JobsConfig {
        let state = self.lock();
        JobsConfig {
            window_ms: state.window_ms,
            max_actions: state.max_actions,
            payout_multiplier_percent: state.payout_multiplier_percent,
            vault_payouts: state.vault_payouts,
        }
        .normalized()
    }

    pub fn replace_config(&self, config: JobsConfig) {
        let config = config.normalized();
        let mut state = self.lock();
        state.window_ms = config.window_ms;
        state.max_actions = config.max_actions;
        state.payout_multiplier_percent = config.payout_multiplier_percent;
        state.vault_payouts = config.vault_payouts;
        state.revision = state.revision.saturating_add(1);
    }

    pub fn reload_config(&self, store: &dyn ConfigStore) -> SdkResult<JobsConfig> {
        let config = load_config(store)?;
        self.replace_config(config.clone());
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
        let workers = state
            .workers
            .iter()
            .map(|(player, record)| {
                (
                    *player,
                    StoredWorker {
                        jobs: record.jobs.clone(),
                        actions: record
                            .actions
                            .iter()
                            .map(|(job, stamps)| (*job, stamps.iter().copied().collect()))
                            .collect(),
                    },
                )
            })
            .collect();
        Some((
            dir,
            state.revision,
            StoredState {
                version: STATE_VERSION,
                workers,
                total_payout: state.total_payout,
                total_actions: state.total_actions,
                rate_limit_hits: state.rate_limit_hits,
                vault_paid: state.vault_paid,
                vault_failures: state.vault_failures,
            },
        ))
    }

    /// Restores workers, job XP and counters after a crash or restart.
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
        let mut workers = BTreeMap::new();
        for (player, worker) in stored.workers {
            if worker.jobs.is_empty() {
                continue;
            }
            let actions = worker
                .actions
                .into_iter()
                .map(|(job, stamps)| (job, stamps.into_iter().collect()))
                .collect();
            workers.insert(
                player,
                WorkerRecord {
                    jobs: worker.jobs,
                    actions,
                },
            );
        }
        let mut state = self.lock();
        state.workers = workers;
        state.total_payout = stored.total_payout;
        state.total_actions = stored.total_actions;
        state.rate_limit_hits = stored.rate_limit_hits;
        state.vault_paid = stored.vault_paid;
        state.vault_failures = stored.vault_failures;
        state.revision = state.revision.saturating_add(1);
        Ok(true)
    }

    /// Atomically persists job state without holding the state mutex.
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

    pub fn set_rate_limit(&self, max_actions: usize, window_ms: u64) -> Result<(), &'static str> {
        if max_actions == 0 || window_ms == 0 {
            return Err("rate limit and window must be greater than zero");
        }
        {
            let mut state = self.lock();
            state.max_actions = max_actions;
            state.window_ms = window_ms;
            state.revision = state.revision.saturating_add(1);
        }
        self.persist_state_async();
        Ok(())
    }

    pub fn join(&self, player: PlayerId, job: Job) -> Result<EmploymentView, JobError> {
        let view = {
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
            EmploymentView {
                player,
                job,
                level: 1,
                xp: 0,
            }
        };
        self.persist_state_async();
        Ok(view)
    }

    pub fn leave(&self, player: PlayerId, job: Job) -> Result<(), JobError> {
        {
            let mut state = self.lock();
            let removed = state
                .workers
                .get_mut(&player)
                .is_some_and(|record| record.jobs.remove(&job).is_some());
            if !removed {
                return Err(JobError::NotEmployed);
            }
            state.revision = state.revision.saturating_add(1);
        }
        self.persist_state_async();
        Ok(())
    }

    /// Sets exact job XP for a player (admin override), enrolling them in the job if needed.
    pub fn set_job_xp(&self, player: PlayerId, job: Job, xp: u64) -> EmploymentView {
        let view = {
            let mut state = self.lock();
            let record = state.workers.entry(player).or_insert_with(|| WorkerRecord {
                jobs: BTreeMap::new(),
                actions: BTreeMap::new(),
            });
            record.jobs.insert(job, xp);
            state.revision = state.revision.saturating_add(1);
            EmploymentView {
                player,
                job,
                level: job_level(xp),
                xp,
            }
        };
        self.persist_state_async();
        view
    }

    /// Removes every job and cooldown for `player`, returning whether data existed.
    pub fn reset_player(&self, player: PlayerId) -> bool {
        let removed = {
            let mut state = self.lock();
            let removed = state.workers.remove(&player).is_some();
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

    pub fn note_vault_outcome(&self, paid: bool, amount: u64) {
        {
            let mut state = self.lock();
            if paid {
                state.vault_paid = state.vault_paid.saturating_add(amount);
            } else {
                state.vault_failures = state.vault_failures.saturating_add(1);
            }
            state.revision = state.revision.saturating_add(1);
        }
        self.persist_state_async();
    }

    /// Performs one job action at `now_ms`, enforcing the anti-farm rate limit.
    pub fn perform_action(
        &self,
        player: PlayerId,
        job: Job,
        now_ms: u64,
    ) -> Result<JobActionResult, JobError> {
        let outcome = (|| {
            let mut state = self.lock();
            let window_ms = state.window_ms;
            let max_actions = state.max_actions;
            let multiplier = state.payout_multiplier_percent.max(1);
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
            let payout = payout_for(job, level).saturating_mul(multiplier) / 100;
            let payout = payout.max(1);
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
        })();
        if outcome.is_ok() || outcome == Err(JobError::RateLimited) {
            self.persist_state_async();
        }
        outcome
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
            vault_paid: state.vault_paid,
            vault_failures: state.vault_failures,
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
                PanelWidget::metric("vault_paid", snapshot.vault_paid as f64),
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
    pub vault_paid: u64,
    pub vault_failures: u64,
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

fn resolve_player(
    server: &dyn sunrise_plugin_sdk::prelude::ServerContext,
    raw: &str,
) -> Option<PlayerId> {
    server
        .player_by_name(raw)
        .or_else(|| server.offline_player_by_name(raw).map(|player| player.id()))
}

fn handle_jobs_admin_command(
    service: &JobsService,
    ctx: &CommandContext<'_>,
    server: &mut dyn sunrise_plugin_sdk::prelude::ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(sub) = ctx.args.first().map(String::as_str) else {
        let usage = format!("{JOBS_PREFIX} Usage: /jobsadmin <reload|setlimit|setxp|reset|status>");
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
                        "{JOBS_PREFIX} Config reloaded: max_actions={} window_ms={} multiplier={}% vault={}",
                        config.max_actions,
                        config.window_ms,
                        config.payout_multiplier_percent,
                        config.vault_payouts
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{JOBS_PREFIX} Reload failed: {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "setlimit" => {
            let (Some(raw_max), Some(raw_window)) = (ctx.args.get(1), ctx.args.get(2)) else {
                return CommandResult::Usage(
                    "/jobsadmin setlimit <max_actions> <window_ms>".to_owned(),
                );
            };
            let (Ok(max_actions), Ok(window_ms)) =
                (raw_max.parse::<usize>(), raw_window.parse::<u64>())
            else {
                let message = format!("{JOBS_PREFIX} Invalid rate limit values.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            match service.set_rate_limit(max_actions, window_ms) {
                Ok(()) => {
                    let message = format!(
                        "{JOBS_PREFIX} Rate limit set to {max_actions} actions per {window_ms} ms."
                    );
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
        "setxp" => {
            let (Some(raw_player), Some(raw_job), Some(raw_xp)) =
                (ctx.args.get(1), ctx.args.get(2), ctx.args.get(3))
            else {
                return CommandResult::Usage("/jobsadmin setxp <player> <job> <xp>".to_owned());
            };
            let Some(player) = resolve_player(server, raw_player) else {
                let message = format!("{JOBS_PREFIX} Unknown player '{raw_player}'.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let job = match raw_job.parse::<Job>() {
                Ok(job) => job,
                Err(err) => {
                    let message = format!("{JOBS_PREFIX} {err}");
                    sink.send_message(&message);
                    return CommandResult::Error(message);
                }
            };
            let Ok(xp) = raw_xp.parse::<u64>() else {
                let message = format!("{JOBS_PREFIX} XP must be a non-negative integer.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let view = service.set_job_xp(player, job, xp);
            let message = format!(
                "{JOBS_PREFIX} Set {} to {} xp (lvl {}).",
                view.job, view.xp, view.level
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "reset" => {
            let Some(raw_player) = ctx.args.get(1) else {
                return CommandResult::Usage("/jobsadmin reset <player>".to_owned());
            };
            let Some(player) = resolve_player(server, raw_player) else {
                let message = format!("{JOBS_PREFIX} Unknown player '{raw_player}'.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let removed = service.reset_player(player);
            let message = if removed {
                format!("{JOBS_PREFIX} Reset jobs for {raw_player}.")
            } else {
                format!("{JOBS_PREFIX} {raw_player} had no job data.")
            };
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "status" => {
            let snapshot = service.panel_snapshot();
            let message = format!(
                "{JOBS_PREFIX} workers={} employed={} actions={} payout={} rate_limit_hits={} vault_paid={} vault_failures={}",
                snapshot.workers,
                snapshot.employed,
                snapshot.total_actions,
                snapshot.total_payout,
                snapshot.rate_limit_hits,
                snapshot.vault_paid,
                snapshot.vault_failures
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        other => {
            let usage = format!("{JOBS_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&usage);
            CommandResult::Usage(usage)
        }
    }
}

fn register_commands(ctx: &mut PluginContext<'_>, service: Arc<JobsService>) -> SdkResult<()> {
    let jobs_service = Arc::clone(&service);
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
    let admin_service = Arc::clone(&service);
    ctx.register_command(
        CommandSpec::new("jobsadmin")
            .permission(ADMIN_PERMISSION)
            .description("Manage jobs config, rate limits and job XP")
            .usage("/jobsadmin <reload|setlimit|setxp|reset|status>")
            .subcommand(CommandSpec::new("reload"))
            .subcommand(
                CommandSpec::new("setlimit")
                    .arg(ArgSpec::required("max_actions"))
                    .arg(ArgSpec::required("window_ms")),
            )
            .subcommand(
                CommandSpec::new("setxp")
                    .arg(ArgSpec::required("player").with_type(ArgumentType::Word))
                    .arg(ArgSpec::required("job").with_type(ArgumentType::Word))
                    .arg(ArgSpec::required("xp")),
            )
            .subcommand(
                CommandSpec::new("reset")
                    .arg(ArgSpec::required("player").with_type(ArgumentType::Word)),
            )
            .subcommand(CommandSpec::new("status")),
        Box::new(move |command_ctx, server, sink| {
            handle_jobs_admin_command(&admin_service, command_ctx, server, sink)
        }),
    )?;
    Ok(())
}

fn pay_vault(
    service: &JobsService,
    server: &mut dyn sunrise_plugin_sdk::prelude::ServerContext,
    result: &JobActionResult,
) {
    if !service.config().vault_payouts {
        return;
    }
    let Some(provider) = server.services().get::<Arc<dyn EconomyProvider>>() else {
        return;
    };
    match provider.deposit(result.player, result.payout as f64) {
        Ok(_) => service.note_vault_outcome(true, result.payout),
        Err(_) => service.note_vault_outcome(false, result.payout),
    }
}

fn register_events(ctx: &mut PluginContext<'_>, service: Arc<JobsService>) {
    let break_service = Arc::clone(&service);
    ctx.subscribe::<BlockBreakEvent>(EventPriority::Normal, move |event, server| {
        if event.cancelled {
            return;
        }
        let key = event.block.material.key().key().to_owned();
        let Some(job) = job_for_block(&key) else {
            return;
        };
        if let Ok(result) = break_service.perform_action(event.player, job, system_clock_millis()) {
            pay_vault(&break_service, server, &result);
        }
    });
    let place_service = Arc::clone(&service);
    ctx.subscribe::<BlockPlaceEvent>(EventPriority::Normal, move |event, server| {
        if event.cancelled {
            return;
        }
        if let Ok(result) =
            place_service.perform_action(event.player, Job::Builder, system_clock_millis())
        {
            pay_vault(&place_service, server, &result);
        }
    });
    let hit_service = Arc::clone(&service);
    ctx.subscribe::<EntityDamageByEntityEvent>(EventPriority::Normal, move |event, server| {
        if event.cancelled {
            return;
        }
        let Some(player) = server.player_by_entity(event.damager_id) else {
            return;
        };
        if let Ok(result) = hit_service.perform_action(player, Job::Hunter, system_clock_millis()) {
            pay_vault(&hit_service, server, &result);
        }
    });
}

impl Plugin for SunriseJobsPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let config_result = {
            let store = ctx.config();
            let loaded = load_config(&store);
            if !store.exists(CONFIG_PATH) {
                let config = JobsConfig::default().normalized();
                save_config(&store, &config)?;
                Ok(config)
            } else {
                loaded
            }
        };
        match config_result {
            Ok(config) => self.service.replace_config(config),
            Err(err) => ctx.logger().warn(
                PLUGIN_NAME,
                &format!("failed to load config, using defaults: {err}"),
            ),
        }
        self.service.set_data_dir(ctx.data_dir());
        if let Err(err) = self.service.load_state() {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to load state: {err}"));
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

    use sunrise_plugin_sdk::config::MemoryConfigStore;
    use sunrise_plugin_sdk::event::dispatch_event;
    use sunrise_plugin_sdk::identity::WorldId;
    use sunrise_plugin_sdk::item::MaterialId;
    use sunrise_plugin_sdk::live_host::LiveServerHost;
    use sunrise_plugin_sdk::manager::{PluginManager, PluginState};
    use sunrise_plugin_sdk::spatial::BlockPos;
    use sunrise_plugin_sdk::world::BlockState;

    fn ok<T, E: fmt::Display>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("unexpected error: {err}"),
        }
    }

    fn temp_data_dir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("sunrise-jobs-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    struct MemoryEconomy {
        balances: Mutex<std::collections::HashMap<PlayerId, f64>>,
    }

    impl MemoryEconomy {
        fn new() -> Self {
            Self {
                balances: Mutex::new(std::collections::HashMap::new()),
            }
        }

        fn balance_of(&self, player: PlayerId) -> f64 {
            self.balances
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&player)
                .copied()
                .unwrap_or(0.0)
        }
    }

    impl EconomyProvider for MemoryEconomy {
        fn currency_name(&self) -> &str {
            "coins"
        }

        fn balance(&self, player: PlayerId) -> f64 {
            self.balance_of(player)
        }

        fn deposit(&self, player: PlayerId, amount: f64) -> SdkResult<f64> {
            let mut balances = self
                .balances
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = balances.entry(player).or_insert(0.0);
            *entry += amount;
            Ok(*entry)
        }

        fn withdraw(&self, player: PlayerId, amount: f64) -> SdkResult<f64> {
            let mut balances = self
                .balances
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = balances.entry(player).or_insert(0.0);
            *entry -= amount;
            Ok(*entry)
        }

        fn has(&self, player: PlayerId, amount: f64) -> bool {
            self.balance_of(player) >= amount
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
        assert_eq!(job_for_block("oak_log"), Some(Job::Woodcutter));
        assert_eq!(job_for_block("iron_ore"), Some(Job::Miner));
        assert_eq!(job_for_block("wheat"), Some(Job::Farmer));
        assert_eq!(job_for_block("glass"), None);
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
    fn config_admin_ops_and_vault_outcomes() {
        let service = JobsService::new();
        let player = PlayerId::new(4);
        let view = service.set_job_xp(player, Job::Miner, 250);
        assert_eq!(view.level, 3);
        assert_eq!(service.job_xp(player, Job::Miner), Some(250));
        assert!(service.reset_player(player));
        assert!(!service.reset_player(player));
        service.note_vault_outcome(true, 30);
        service.note_vault_outcome(false, 0);
        let snapshot = service.panel_snapshot();
        assert_eq!(snapshot.vault_paid, 30);
        assert_eq!(snapshot.vault_failures, 1);
        let store = MemoryConfigStore::new();
        let config = JobsConfig {
            window_ms: 5_000,
            max_actions: 5,
            payout_multiplier_percent: 150,
            vault_payouts: false,
        };
        ok(save_config(&store, &config));
        assert_eq!(ok(load_config(&store)), config);
        ok(service.reload_config(&store));
        ok(service.join(player, Job::Miner));
        let result = ok(service.perform_action(player, Job::Miner, 1_000));
        assert_eq!(result.payout, 22);
    }

    #[test]
    fn crash_restart_restores_workers_xp_and_counters() {
        let dir = std::env::temp_dir().join(format!("sunrise-jobs-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        ok(std::fs::create_dir_all(&dir));
        let service = JobsService::new();
        service.set_data_dir(dir.clone());
        let player = PlayerId::new(8);
        ok(service.join(player, Job::Miner));
        ok(service.perform_action(player, Job::Miner, 1_000));
        service.note_vault_outcome(true, 15);
        ok(service.persist_state());

        let restarted = JobsService::new();
        restarted.set_data_dir(dir.clone());
        assert!(ok(restarted.load_state()));
        assert_eq!(restarted.job_xp(player, Job::Miner), Some(4));
        assert_eq!(restarted.panel_snapshot().total_actions, 1);
        assert_eq!(restarted.panel_snapshot().vault_paid, 15);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn block_break_hook_pays_through_vault() {
        let dir = temp_data_dir("block_break_hook_pays_through_vault");
        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        let economy = Arc::new(MemoryEconomy::new());
        let provider: Arc<dyn EconomyProvider> = Arc::clone(&economy) as Arc<dyn EconomyProvider>;
        let owner = host.service_owner("tests");
        ok(host.services_mut().register(owner, Arc::new(provider)));
        let mut manager = PluginManager::new();
        let plugin = SunriseJobsPlugin::new();
        let service = plugin.service();
        assert!(manager.register(Box::new(plugin)).is_ok());
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let player = PlayerId::new(6);
        ok(service.join(player, Job::Miner));
        let world = ok(WorldId::new("overworld"));
        let mut event = BlockBreakEvent {
            pos: BlockPos::new(0, 64, 0),
            world,
            block: BlockState::new(MaterialId::vanilla("stone")),
            player,
            drop_items: true,
            exp_to_drop: 0,
            cancelled: false,
        };
        ok(dispatch_event(&mut host, &mut event));
        assert_eq!(service.job_xp(player, Job::Miner), Some(4));
        assert_eq!(economy.balance_of(player), 15.0);
        assert_eq!(service.panel_snapshot().vault_paid, 15);
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enable_disable_round_trip() {
        let dir = temp_data_dir("roundtrip");
        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        let mut manager = PluginManager::new();
        assert!(manager.register(Box::new(SunriseJobsPlugin::new())).is_ok());
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
