#![forbid(unsafe_code)]
//! `sunrise-tickets`: in-game player support tickets with staff triage and panel export.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::brigadier::ArgumentType;
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::config::{ConfigStore, ScopedConfigStore};
use sunrise_plugin_sdk::error::{SdkError, SdkResult};
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext, ServerContext};

mod storage;
use crate::storage::{atomic_write, confined_read_path, confined_write_path};

pub const PLUGIN_NAME: &str = "sunrise-tickets";
pub const TICKET_PREFIX: &str = "[Tickets]";
pub const STAFF_PERMISSION: &str = "sunrise.tickets.staff";
pub const CONFIG_PATH: &str = "tickets.toml";
pub const STATE_FILE: &str = "tickets-state.json";
const STATE_VERSION: u32 = 1;
pub const DEFAULT_PAGE_SIZE: usize = 10;
pub const MAX_PAGE_SIZE: usize = 50;
pub const DEFAULT_COOLDOWN_MS: u64 = 3_000;
pub const MAX_TICKETS: usize = 10_000;
pub const MAX_OPEN_PER_PLAYER: usize = 5;
pub const MAX_SUBJECT_LEN: usize = 64;
pub const MAX_BODY_LEN: usize = 512;
pub const MAX_COMMENT_LEN: usize = 256;
pub const MAX_COMMENTS_PER_TICKET: usize = 50;

fn current_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TicketsConfig {
    pub cooldown_ms: u64,
    pub comment_cooldown_ms: u64,
    pub page_size: usize,
    pub notify_staff: bool,
    pub notify_owner: bool,
}

impl Default for TicketsConfig {
    fn default() -> Self {
        Self {
            cooldown_ms: DEFAULT_COOLDOWN_MS,
            comment_cooldown_ms: DEFAULT_COOLDOWN_MS,
            page_size: DEFAULT_PAGE_SIZE,
            notify_staff: true,
            notify_owner: true,
        }
    }
}

impl TicketsConfig {
    #[must_use]
    pub fn normalized(mut self) -> Self {
        self.cooldown_ms = self.cooldown_ms.clamp(0, 600_000);
        self.comment_cooldown_ms = self.comment_cooldown_ms.clamp(0, 600_000);
        self.page_size = self.page_size.clamp(1, MAX_PAGE_SIZE);
        self
    }
}

pub fn load_config(store: &dyn ConfigStore) -> SdkResult<TicketsConfig> {
    match store.load_raw(CONFIG_PATH)? {
        Some(raw) => toml::from_str::<TicketsConfig>(&raw)
            .map(TicketsConfig::normalized)
            .map_err(|err| SdkError::ConfigError(format!("invalid {CONFIG_PATH}: {err}"))),
        None => Ok(TicketsConfig::default().normalized()),
    }
}

pub fn save_config(store: &dyn ConfigStore, config: &TicketsConfig) -> SdkResult<()> {
    let normalized = config.clone().normalized();
    let raw = toml::to_string(&normalized)
        .map_err(|err| SdkError::ConfigError(format!("failed to render {CONFIG_PATH}: {err}")))?;
    store.save_raw(CONFIG_PATH, &raw)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    Low,
    #[default]
    Normal,
    High,
    Urgent,
}

impl Priority {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Normal => "normal",
            Self::High => "high",
            Self::Urgent => "urgent",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "low" => Some(Self::Low),
            "normal" | "medium" => Some(Self::Normal),
            "high" => Some(Self::High),
            "urgent" | "critical" => Some(Self::Urgent),
            _ => None,
        }
    }

    const fn rank(self) -> u8 {
        match self {
            Self::Low => 0,
            Self::Normal => 1,
            Self::High => 2,
            Self::Urgent => 3,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TicketStatus {
    #[default]
    Open,
    Claimed,
    Closed,
}

impl TicketStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Claimed => "claimed",
            Self::Closed => "closed",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "open" => Some(Self::Open),
            "claimed" | "in_progress" => Some(Self::Claimed),
            "closed" | "resolved" => Some(Self::Closed),
            _ => None,
        }
    }

    const fn rank(self) -> u8 {
        match self {
            Self::Open => 0,
            Self::Claimed => 1,
            Self::Closed => 2,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TicketError {
    InvalidSubject,
    InvalidBody,
    InvalidComment,
    InvalidPriority,
    InvalidStatus,
    NotFound,
    TicketLimitReached,
    TooManyOpenTickets,
    TooManyComments,
    TicketClosed,
    AlreadyClosed,
    NotClosed,
    AlreadyClaimed,
    CooldownActive,
}

impl fmt::Display for TicketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSubject => f.write_str("subject must be 1-64 printable characters"),
            Self::InvalidBody => f.write_str("message must be 1-512 printable characters"),
            Self::InvalidComment => f.write_str("comment must be 1-256 printable characters"),
            Self::InvalidPriority => f.write_str("priority must be low, normal, high or urgent"),
            Self::InvalidStatus => f.write_str("status must be open, claimed or closed"),
            Self::NotFound => f.write_str("ticket was not found"),
            Self::TicketLimitReached => f.write_str("ticket limit reached"),
            Self::TooManyOpenTickets => f.write_str("too many open tickets for this player"),
            Self::TooManyComments => f.write_str("comment limit reached for this ticket"),
            Self::TicketClosed => f.write_str("ticket is closed"),
            Self::AlreadyClosed => f.write_str("ticket is already closed"),
            Self::NotClosed => f.write_str("ticket is not closed"),
            Self::AlreadyClaimed => {
                f.write_str("ticket is already claimed by another staff member")
            }
            Self::CooldownActive => f.write_str("ticket cooldown is still active"),
        }
    }
}

impl std::error::Error for TicketError {}

fn valid_subject(subject: &str) -> bool {
    let trimmed = subject.trim();
    !trimmed.is_empty()
        && trimmed.chars().count() <= MAX_SUBJECT_LEN
        && !trimmed.chars().any(char::is_control)
}

fn valid_body(body: &str) -> bool {
    let trimmed = body.trim();
    !trimmed.is_empty()
        && trimmed.chars().count() <= MAX_BODY_LEN
        && !trimmed.chars().any(char::is_control)
}

fn valid_comment(comment: &str) -> bool {
    let trimmed = comment.trim();
    !trimmed.is_empty()
        && trimmed.chars().count() <= MAX_COMMENT_LEN
        && !trimmed.chars().any(char::is_control)
}

fn clean_actor_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        "Unknown".to_owned()
    } else {
        trimmed.chars().take(32).collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TicketComment {
    pub author: u128,
    pub author_name: String,
    pub body: String,
    pub staff: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TicketView {
    pub id: u64,
    pub subject: String,
    pub body: String,
    pub opener: u128,
    pub opener_name: String,
    pub status: TicketStatus,
    pub priority: Priority,
    pub assignee: Option<u128>,
    pub assignee_name: Option<String>,
    pub closed_by: Option<String>,
    pub comments: Vec<TicketComment>,
    pub reopen_count: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TicketSummary {
    pub id: u64,
    pub subject: String,
    pub status: TicketStatus,
    pub priority: Priority,
    pub opener: u128,
    pub opener_name: String,
    pub assignee_name: Option<String>,
    pub comment_count: usize,
    pub reopen_count: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TicketPage {
    pub tickets: Vec<TicketSummary>,
    pub page: usize,
    pub pages: usize,
    pub page_size: usize,
    pub total: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredTicket {
    id: u64,
    subject: String,
    body: String,
    opener: PlayerId,
    opener_name: String,
    status: TicketStatus,
    priority: Priority,
    assignee: Option<PlayerId>,
    assignee_name: Option<String>,
    closed_by: Option<String>,
    comments: Vec<TicketComment>,
    reopen_count: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredState {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    tickets: Vec<StoredTicket>,
    #[serde(default)]
    next_id: u64,
    #[serde(default)]
    total_comments: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TicketPanelSnapshot {
    pub plugin: String,
    pub total_tickets: usize,
    pub open_tickets: usize,
    pub claimed_tickets: usize,
    pub closed_tickets: usize,
    pub urgent_tickets: usize,
    pub high_tickets: usize,
    pub normal_tickets: usize,
    pub low_tickets: usize,
    pub total_comments: u64,
    pub reopened_tickets: usize,
    pub revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TicketRecord {
    id: u64,
    subject: String,
    body: String,
    opener: PlayerId,
    opener_name: String,
    status: TicketStatus,
    priority: Priority,
    assignee: Option<PlayerId>,
    assignee_name: Option<String>,
    closed_by: Option<String>,
    comments: Vec<TicketComment>,
    reopen_count: u32,
}

impl TicketRecord {
    fn view(&self) -> TicketView {
        TicketView {
            id: self.id,
            subject: self.subject.clone(),
            body: self.body.clone(),
            opener: self.opener.0,
            opener_name: self.opener_name.clone(),
            status: self.status,
            priority: self.priority,
            assignee: self.assignee.map(|id| id.0),
            assignee_name: self.assignee_name.clone(),
            closed_by: self.closed_by.clone(),
            comments: self.comments.clone(),
            reopen_count: self.reopen_count,
        }
    }

    fn summary(&self) -> TicketSummary {
        TicketSummary {
            id: self.id,
            subject: self.subject.clone(),
            status: self.status,
            priority: self.priority,
            opener: self.opener.0,
            opener_name: self.opener_name.clone(),
            assignee_name: self.assignee_name.clone(),
            comment_count: self.comments.len(),
            reopen_count: self.reopen_count,
        }
    }
}

struct TicketState {
    tickets: BTreeMap<u64, TicketRecord>,
    config: TicketsConfig,
    next_id: u64,
    total_comments: u64,
    revision: u64,
    last_create_ms: BTreeMap<PlayerId, u64>,
    last_comment_ms: BTreeMap<PlayerId, u64>,
}

pub struct TicketService {
    state: Mutex<TicketState>,
    data_dir: Mutex<Option<PathBuf>>,
    write_lock: Arc<Mutex<()>>,
    last_written_revision: Arc<Mutex<u64>>,
}

fn sort_summaries(summaries: &mut [TicketSummary]) {
    summaries.sort_by_key(|summary| {
        (
            summary.status.rank(),
            Reverse(summary.priority.rank()),
            Reverse(summary.id),
        )
    });
}

impl TicketService {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(TicketState {
                tickets: BTreeMap::new(),
                config: TicketsConfig::default().normalized(),
                next_id: 1,
                total_comments: 0,
                revision: 0,
                last_create_ms: BTreeMap::new(),
                last_comment_ms: BTreeMap::new(),
            }),
            data_dir: Mutex::new(None),
            write_lock: Arc::new(Mutex::new(())),
            last_written_revision: Arc::new(Mutex::new(0)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, TicketState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[must_use]
    pub fn config(&self) -> TicketsConfig {
        self.lock().config.clone()
    }

    pub fn replace_config(&self, config: TicketsConfig) {
        self.lock().config = config.normalized();
    }

    pub fn reload_config(&self, store: &dyn ConfigStore) -> SdkResult<TicketsConfig> {
        let config = load_config(store)?;
        self.replace_config(config.clone());
        Ok(config)
    }

    pub fn persist_config(&self, store: &dyn ConfigStore) -> SdkResult<()> {
        save_config(store, &self.config())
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
            tickets: state
                .tickets
                .values()
                .map(|ticket| StoredTicket {
                    id: ticket.id,
                    subject: ticket.subject.clone(),
                    body: ticket.body.clone(),
                    opener: ticket.opener,
                    opener_name: ticket.opener_name.clone(),
                    status: ticket.status,
                    priority: ticket.priority,
                    assignee: ticket.assignee,
                    assignee_name: ticket.assignee_name.clone(),
                    closed_by: ticket.closed_by.clone(),
                    comments: ticket.comments.clone(),
                    reopen_count: ticket.reopen_count,
                })
                .collect(),
            next_id: state.next_id,
            total_comments: state.total_comments,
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
        if stored.version != STATE_VERSION {
            return Err(format!(
                "unsupported {STATE_FILE} version {} (expected {STATE_VERSION})",
                stored.version
            ));
        }
        if stored.tickets.len() > MAX_TICKETS {
            return Err("persisted ticket limit exceeded".to_owned());
        }
        let mut tickets = BTreeMap::new();
        let mut total_comments = 0u64;
        for entry in stored.tickets {
            if !valid_subject(&entry.subject)
                || !valid_body(&entry.body)
                || entry.comments.len() > MAX_COMMENTS_PER_TICKET
                || entry
                    .comments
                    .iter()
                    .any(|comment| !valid_comment(&comment.body))
            {
                return Err("invalid persisted ticket".to_owned());
            }
            if tickets.contains_key(&entry.id) {
                return Err("duplicate persisted ticket".to_owned());
            }
            total_comments = total_comments.saturating_add(entry.comments.len() as u64);
            tickets.insert(
                entry.id,
                TicketRecord {
                    id: entry.id,
                    subject: entry.subject.trim().to_owned(),
                    body: entry.body.trim().to_owned(),
                    opener: entry.opener,
                    opener_name: entry.opener_name,
                    status: entry.status,
                    priority: entry.priority,
                    assignee: entry.assignee,
                    assignee_name: entry.assignee_name,
                    closed_by: entry.closed_by,
                    comments: entry.comments,
                    reopen_count: entry.reopen_count,
                },
            );
        }
        let next_id = stored
            .next_id
            .max(tickets.keys().copied().max().unwrap_or(0).saturating_add(1));
        let mut state = self.lock();
        state.tickets = tickets;
        state.next_id = next_id;
        state.total_comments = stored.total_comments.max(total_comments);
        state.last_create_ms.clear();
        state.last_comment_ms.clear();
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
        let mut last = self
            .last_written_revision
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if revision < *last {
            return Ok(());
        }
        let bytes = serde_json::to_vec(&stored).map_err(|err| err.to_string())?;
        let path = confined_write_path(&dir, Path::new(STATE_FILE)).map_err(|e| e.to_string())?;
        atomic_write(&path, &bytes).map_err(|e| e.to_string())?;
        *last = revision;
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

    pub fn create_ticket(
        &self,
        opener: PlayerId,
        opener_name: &str,
        subject: &str,
        body: &str,
        priority: Priority,
    ) -> Result<TicketView, TicketError> {
        self.create_ticket_inner(opener, opener_name, subject, body, priority, None)
    }

    pub fn create_ticket_at(
        &self,
        opener: PlayerId,
        opener_name: &str,
        subject: &str,
        body: &str,
        priority: Priority,
        now_ms: u64,
    ) -> Result<TicketView, TicketError> {
        self.create_ticket_inner(opener, opener_name, subject, body, priority, Some(now_ms))
    }

    fn create_ticket_inner(
        &self,
        opener: PlayerId,
        opener_name: &str,
        subject: &str,
        body: &str,
        priority: Priority,
        now_ms: Option<u64>,
    ) -> Result<TicketView, TicketError> {
        if !valid_subject(subject) {
            return Err(TicketError::InvalidSubject);
        }
        if !valid_body(body) {
            return Err(TicketError::InvalidBody);
        }
        let mut state = self.lock();
        if let Some(now) = now_ms {
            let cooldown = state.config.cooldown_ms;
            if let Some(last) = state.last_create_ms.get(&opener)
                && now < last.saturating_add(cooldown)
            {
                return Err(TicketError::CooldownActive);
            }
        }
        if state.tickets.len() >= MAX_TICKETS {
            return Err(TicketError::TicketLimitReached);
        }
        let open_count = state
            .tickets
            .values()
            .filter(|ticket| ticket.opener == opener && ticket.status != TicketStatus::Closed)
            .count();
        if open_count >= MAX_OPEN_PER_PLAYER {
            return Err(TicketError::TooManyOpenTickets);
        }
        let id = state.next_id;
        state.next_id = state.next_id.saturating_add(1);
        let record = TicketRecord {
            id,
            subject: subject.trim().to_owned(),
            body: body.trim().to_owned(),
            opener,
            opener_name: clean_actor_name(opener_name),
            status: TicketStatus::Open,
            priority,
            assignee: None,
            assignee_name: None,
            closed_by: None,
            comments: Vec::new(),
            reopen_count: 0,
        };
        let view = record.view();
        state.tickets.insert(id, record);
        if let Some(now) = now_ms {
            state.last_create_ms.insert(opener, now);
        }
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    #[must_use]
    pub fn view_ticket(&self, id: u64) -> Option<TicketView> {
        self.lock().tickets.get(&id).map(TicketRecord::view)
    }

    #[must_use]
    pub fn list_tickets(&self) -> Vec<TicketSummary> {
        let mut summaries: Vec<TicketSummary> = self
            .lock()
            .tickets
            .values()
            .map(TicketRecord::summary)
            .collect();
        sort_summaries(&mut summaries);
        summaries
    }

    #[must_use]
    pub fn list_tickets_for_player(&self, player: PlayerId) -> Vec<TicketSummary> {
        let mut summaries: Vec<TicketSummary> = self
            .lock()
            .tickets
            .values()
            .filter(|ticket| ticket.opener == player)
            .map(TicketRecord::summary)
            .collect();
        sort_summaries(&mut summaries);
        summaries
    }

    /// Filters tickets by owner, status and search query, then returns one page.
    #[must_use]
    pub fn list_tickets_page(
        &self,
        player_filter: Option<PlayerId>,
        status: Option<TicketStatus>,
        query: &str,
        page: usize,
        page_size: usize,
    ) -> TicketPage {
        let page_size = page_size.clamp(1, MAX_PAGE_SIZE);
        let needle = query.trim().to_ascii_lowercase();
        let state = self.lock();
        let mut summaries: Vec<TicketSummary> = state
            .tickets
            .values()
            .filter(|ticket| player_filter.is_none_or(|player| ticket.opener == player))
            .filter(|ticket| status.is_none_or(|status| ticket.status == status))
            .filter(|ticket| {
                if needle.is_empty() {
                    return true;
                }
                ticket.id.to_string().contains(needle.as_str())
                    || ticket
                        .subject
                        .to_ascii_lowercase()
                        .contains(needle.as_str())
                    || ticket.body.to_ascii_lowercase().contains(needle.as_str())
                    || ticket
                        .opener_name
                        .to_ascii_lowercase()
                        .contains(needle.as_str())
                    || ticket
                        .assignee_name
                        .as_deref()
                        .is_some_and(|name| name.to_ascii_lowercase().contains(needle.as_str()))
                    || ticket.comments.iter().any(|comment| {
                        comment.body.to_ascii_lowercase().contains(needle.as_str())
                            || comment
                                .author_name
                                .to_ascii_lowercase()
                                .contains(needle.as_str())
                    })
            })
            .map(TicketRecord::summary)
            .collect();
        sort_summaries(&mut summaries);
        let total = summaries.len();
        let pages = total.div_ceil(page_size);
        let current = page.min(pages.saturating_sub(1));
        let start = current.saturating_mul(page_size);
        let end = (start + page_size).min(total);
        TicketPage {
            tickets: summaries.get(start..end).unwrap_or(&[]).to_vec(),
            page: current,
            pages,
            page_size,
            total,
        }
    }

    pub fn claim_ticket(
        &self,
        id: u64,
        staff: PlayerId,
        staff_name: &str,
    ) -> Result<TicketView, TicketError> {
        let mut state = self.lock();
        let Some(ticket) = state.tickets.get_mut(&id) else {
            return Err(TicketError::NotFound);
        };
        if ticket.status == TicketStatus::Closed {
            return Err(TicketError::TicketClosed);
        }
        if ticket.status == TicketStatus::Claimed && ticket.assignee != Some(staff) {
            return Err(TicketError::AlreadyClaimed);
        }
        ticket.status = TicketStatus::Claimed;
        ticket.assignee = Some(staff);
        ticket.assignee_name = Some(clean_actor_name(staff_name));
        let view = ticket.view();
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    pub fn set_priority(&self, id: u64, priority: Priority) -> Result<TicketView, TicketError> {
        let mut state = self.lock();
        let Some(ticket) = state.tickets.get_mut(&id) else {
            return Err(TicketError::NotFound);
        };
        ticket.priority = priority;
        let view = ticket.view();
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    pub fn comment_ticket(
        &self,
        id: u64,
        author: PlayerId,
        author_name: &str,
        body: &str,
        staff: bool,
    ) -> Result<TicketView, TicketError> {
        self.comment_ticket_inner(id, author, author_name, body, staff, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn comment_ticket_at(
        &self,
        id: u64,
        author: PlayerId,
        author_name: &str,
        body: &str,
        staff: bool,
        now_ms: u64,
    ) -> Result<TicketView, TicketError> {
        self.comment_ticket_inner(id, author, author_name, body, staff, Some(now_ms))
    }

    #[allow(clippy::too_many_arguments)]
    fn comment_ticket_inner(
        &self,
        id: u64,
        author: PlayerId,
        author_name: &str,
        body: &str,
        staff: bool,
        now_ms: Option<u64>,
    ) -> Result<TicketView, TicketError> {
        if !valid_comment(body) {
            return Err(TicketError::InvalidComment);
        }
        let mut state = self.lock();
        if let Some(now) = now_ms {
            let cooldown = state.config.comment_cooldown_ms;
            if let Some(last) = state.last_comment_ms.get(&author)
                && now < last.saturating_add(cooldown)
            {
                return Err(TicketError::CooldownActive);
            }
        }
        let Some(ticket) = state.tickets.get_mut(&id) else {
            return Err(TicketError::NotFound);
        };
        if ticket.status == TicketStatus::Closed {
            return Err(TicketError::TicketClosed);
        }
        if ticket.comments.len() >= MAX_COMMENTS_PER_TICKET {
            return Err(TicketError::TooManyComments);
        }
        ticket.comments.push(TicketComment {
            author: author.0,
            author_name: clean_actor_name(author_name),
            body: body.trim().to_owned(),
            staff,
        });
        let view = ticket.view();
        if let Some(now) = now_ms {
            state.last_comment_ms.insert(author, now);
        }
        state.total_comments = state.total_comments.saturating_add(1);
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    pub fn close_ticket(&self, id: u64, actor_name: &str) -> Result<TicketView, TicketError> {
        let mut state = self.lock();
        let Some(ticket) = state.tickets.get_mut(&id) else {
            return Err(TicketError::NotFound);
        };
        if ticket.status == TicketStatus::Closed {
            return Err(TicketError::AlreadyClosed);
        }
        ticket.status = TicketStatus::Closed;
        ticket.closed_by = Some(clean_actor_name(actor_name));
        let view = ticket.view();
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    pub fn reopen_ticket(&self, id: u64, _actor_name: &str) -> Result<TicketView, TicketError> {
        let mut state = self.lock();
        let Some(ticket) = state.tickets.get_mut(&id) else {
            return Err(TicketError::NotFound);
        };
        if ticket.status != TicketStatus::Closed {
            return Err(TicketError::NotClosed);
        }
        ticket.status = TicketStatus::Open;
        ticket.assignee = None;
        ticket.assignee_name = None;
        ticket.closed_by = None;
        ticket.reopen_count = ticket.reopen_count.saturating_add(1);
        let view = ticket.view();
        state.revision = state.revision.saturating_add(1);
        drop(state);
        self.persist_state_async();
        Ok(view)
    }

    #[must_use]
    pub fn panel_snapshot(&self) -> TicketPanelSnapshot {
        let state = self.lock();
        let mut open_tickets = 0usize;
        let mut claimed_tickets = 0usize;
        let mut closed_tickets = 0usize;
        let mut urgent_tickets = 0usize;
        let mut high_tickets = 0usize;
        let mut normal_tickets = 0usize;
        let mut low_tickets = 0usize;
        let mut reopened_tickets = 0usize;
        for ticket in state.tickets.values() {
            match ticket.status {
                TicketStatus::Open => open_tickets += 1,
                TicketStatus::Claimed => claimed_tickets += 1,
                TicketStatus::Closed => closed_tickets += 1,
            }
            match ticket.priority {
                Priority::Urgent => urgent_tickets += 1,
                Priority::High => high_tickets += 1,
                Priority::Normal => normal_tickets += 1,
                Priority::Low => low_tickets += 1,
            }
            if ticket.reopen_count > 0 {
                reopened_tickets += 1;
            }
        }
        TicketPanelSnapshot {
            plugin: PLUGIN_NAME.to_owned(),
            total_tickets: state.tickets.len(),
            open_tickets,
            claimed_tickets,
            closed_tickets,
            urgent_tickets,
            high_tickets,
            normal_tickets,
            low_tickets,
            total_comments: state.total_comments,
            reopened_tickets,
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
            format!(
                "status: open={} claimed={} closed={}",
                snapshot.open_tickets, snapshot.claimed_tickets, snapshot.closed_tickets
            ),
            format!(
                "priority: urgent={} high={} normal={} low={}",
                snapshot.urgent_tickets,
                snapshot.high_tickets,
                snapshot.normal_tickets,
                snapshot.low_tickets
            ),
        ];
        PanelDescriptor::new(PLUGIN_NAME, Component::text("Sunrise Tickets"))
            .with_revision(snapshot.revision)
            .with_widgets(vec![
                PanelWidget::metric("total_tickets", snapshot.total_tickets as f64),
                PanelWidget::metric("open_tickets", snapshot.open_tickets as f64),
                PanelWidget::metric("claimed_tickets", snapshot.claimed_tickets as f64),
                PanelWidget::metric("closed_tickets", snapshot.closed_tickets as f64),
                PanelWidget::metric("urgent_tickets", snapshot.urgent_tickets as f64),
                PanelWidget::metric("total_comments", snapshot.total_comments as f64),
                PanelWidget::log(lines),
            ])
    }
}

impl Default for TicketService {
    fn default() -> Self {
        Self::new()
    }
}

pub fn plugin_meta() -> PluginMeta {
    PluginMeta::new(PLUGIN_NAME, env!("CARGO_PKG_VERSION")).with_api_version(ApiVersion::new(8, 0))
}

pub struct SunriseTicketsPlugin {
    meta: PluginMeta,
    service: Arc<TicketService>,
}

impl SunriseTicketsPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self::with_service(Arc::new(TicketService::new()))
    }

    #[must_use]
    pub fn with_service(service: Arc<TicketService>) -> Self {
        Self {
            meta: plugin_meta(),
            service,
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<TicketService> {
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

impl Default for SunriseTicketsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

fn parse_id(raw: &str) -> Result<u64, String> {
    raw.trim()
        .parse::<u64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| "Ticket id must be a positive number.".to_owned())
}

fn format_summary(summary: &TicketSummary) -> String {
    format!(
        "#{} [{} / {}] {} (by {}{}, {} comment(s))",
        summary.id,
        summary.status.as_str(),
        summary.priority.as_str(),
        summary.subject,
        summary.opener_name,
        summary
            .assignee_name
            .as_ref()
            .map_or_else(String::new, |name| format!(" -> {name}")),
        summary.comment_count
    )
}

fn staff_allowed(ctx: &CommandContext<'_>, server: &dyn ServerContext) -> bool {
    ctx.actor
        .has_permission(server.permissions(), STAFF_PERMISSION)
}

fn actor_id(ctx: &CommandContext<'_>) -> PlayerId {
    ctx.actor.player_id().unwrap_or_else(|| PlayerId::new(0))
}

fn can_access_ticket(
    ctx: &CommandContext<'_>,
    server: &dyn ServerContext,
    ticket: &TicketView,
) -> bool {
    staff_allowed(ctx, server)
        || ctx
            .actor
            .player_id()
            .is_some_and(|id| id.0 == ticket.opener)
}

pub fn notify_staff(server: &mut dyn ServerContext, message: &str) -> usize {
    let ids = server.online_player_ids();
    let text = Component::text(message.to_owned());
    let mut notified = 0usize;
    for id in ids {
        let allowed = server.permissions().has_permission(id, STAFF_PERMISSION);
        if allowed && server.with_player(id, &mut |player| player.send_component(&text)) {
            notified = notified.saturating_add(1);
        }
    }
    notified
}

pub fn notify_owner(server: &mut dyn ServerContext, owner: PlayerId, message: &str) -> bool {
    let text = Component::text(message.to_owned());
    server.with_player(owner, &mut |player| player.send_component(&text))
}

fn handle_ticket_command(
    service: &TicketService,
    ctx: &CommandContext<'_>,
    server: &mut dyn ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(sub) = ctx.args.first().map(String::as_str) else {
        let usage = format!(
            "{TICKET_PREFIX} Usage: /ticket <create|list|search|view|claim|priority|comment|close|reopen|reload>"
        );
        sink.send_message(&usage);
        return CommandResult::Usage(usage);
    };
    match sub {
        "create" => {
            let Some(opener) = ctx.actor.player_id() else {
                let message = format!("{TICKET_PREFIX} Player-only command.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let (Some(subject), Some(first)) = (ctx.args.get(1), ctx.args.get(2)) else {
                let usage = format!("{TICKET_PREFIX} Usage: /ticket create <subject> <message>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let body = ctx
                .args
                .iter()
                .skip(2)
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            if first.is_empty() {
                let message = format!("{TICKET_PREFIX} {}", TicketError::InvalidBody);
                sink.send_message(&message);
                return CommandResult::Error(message);
            }
            match service.create_ticket_at(
                opener,
                ctx.actor.name(),
                subject,
                &body,
                Priority::Normal,
                current_millis(),
            ) {
                Ok(view) => {
                    if service.config().notify_staff {
                        notify_staff(
                            server,
                            &format!(
                                "{TICKET_PREFIX} New ticket #{} [{}] by {}: {}",
                                view.id,
                                view.priority.as_str(),
                                view.opener_name,
                                view.subject
                            ),
                        );
                    }
                    let message = format!(
                        "{TICKET_PREFIX} Created ticket #{} [{}]: {}",
                        view.id,
                        view.priority.as_str(),
                        view.subject
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{TICKET_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "list" => {
            let staff = staff_allowed(ctx, server);
            let mut status = None;
            let mut page = 1usize;
            let mut index = 1usize;
            if let Some(raw) = ctx.args.get(index) {
                if let Ok(parsed) = raw.parse::<usize>() {
                    page = parsed.max(1);
                    index += 1;
                } else {
                    let Some(parsed_status) = TicketStatus::from_name(raw) else {
                        let message = format!("{TICKET_PREFIX} {}", TicketError::InvalidStatus);
                        sink.send_message(&message);
                        return CommandResult::Error(message);
                    };
                    status = Some(parsed_status);
                    index += 1;
                }
            }
            if let Some(raw) = ctx.args.get(index)
                && let Ok(parsed) = raw.parse::<usize>()
            {
                page = parsed.max(1);
            }
            let player_filter = if staff {
                None
            } else if let Some(player) = ctx.actor.player_id() {
                Some(player)
            } else {
                let message = format!("{TICKET_PREFIX} Staff permission required.");
                sink.send_message(&message);
                return CommandResult::Denied(message);
            };
            let config = service.config();
            let result = service.list_tickets_page(
                player_filter,
                status,
                "",
                page.saturating_sub(1),
                config.page_size,
            );
            let message = if result.tickets.is_empty() {
                format!("{TICKET_PREFIX} No tickets found.")
            } else {
                let lines: Vec<String> = result.tickets.iter().map(format_summary).collect();
                format!(
                    "{TICKET_PREFIX} Tickets (page {}/{} of {}): {}",
                    result.page + 1,
                    result.pages.max(1),
                    result.total,
                    lines.join(" | ")
                )
            };
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "search" => {
            if ctx.args.get(1).is_none() {
                let usage = format!("{TICKET_PREFIX} Usage: /ticket search <query> [page]");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            }
            let staff = staff_allowed(ctx, server);
            let player_filter = if staff {
                None
            } else if let Some(player) = ctx.actor.player_id() {
                Some(player)
            } else {
                let message = format!("{TICKET_PREFIX} Staff permission required.");
                sink.send_message(&message);
                return CommandResult::Denied(message);
            };
            let mut terms: Vec<&str> = ctx.args.iter().skip(1).map(String::as_str).collect();
            let mut page = 1usize;
            if terms.len() > 1
                && let Ok(parsed) = terms.last().copied().unwrap_or_default().parse::<usize>()
            {
                page = parsed.max(1);
                let _ = terms.pop();
            }
            let query = terms.join(" ");
            let config = service.config();
            let result = service.list_tickets_page(
                player_filter,
                None,
                &query,
                page.saturating_sub(1),
                config.page_size,
            );
            let message = if result.tickets.is_empty() {
                format!("{TICKET_PREFIX} No tickets matched '{query}'.")
            } else {
                let lines: Vec<String> = result.tickets.iter().map(format_summary).collect();
                format!(
                    "{TICKET_PREFIX} Search '{query}' (page {}/{} of {}): {}",
                    result.page + 1,
                    result.pages.max(1),
                    result.total,
                    lines.join(" | ")
                )
            };
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "view" => {
            let Some(raw_id) = ctx.args.get(1) else {
                let usage = format!("{TICKET_PREFIX} Usage: /ticket view <id>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let id = match parse_id(raw_id) {
                Ok(id) => id,
                Err(err) => {
                    let message = format!("{TICKET_PREFIX} {err}");
                    sink.send_message(&message);
                    return CommandResult::Error(message);
                }
            };
            let Some(ticket) = service.view_ticket(id) else {
                let message = format!("{TICKET_PREFIX} {}", TicketError::NotFound);
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            if !can_access_ticket(ctx, server, &ticket) {
                let message = format!("{TICKET_PREFIX} You cannot view that ticket.");
                sink.send_message(&message);
                return CommandResult::Denied(message);
            }
            let assignee = ticket
                .assignee_name
                .as_ref()
                .map_or_else(|| "unassigned".to_owned(), Clone::clone);
            let comments: Vec<String> = ticket
                .comments
                .iter()
                .map(|comment| {
                    format!(
                        "{}{}: {}",
                        if comment.staff { "[staff] " } else { "" },
                        comment.author_name,
                        comment.body
                    )
                })
                .collect();
            let message = format!(
                "{TICKET_PREFIX} #{} [{} / {}] {} by {} (assignee: {}, reopen_count: {}): {} | comments: {}",
                ticket.id,
                ticket.status.as_str(),
                ticket.priority.as_str(),
                ticket.subject,
                ticket.opener_name,
                assignee,
                ticket.reopen_count,
                ticket.body,
                if comments.is_empty() {
                    "none".to_owned()
                } else {
                    comments.join(" ; ")
                }
            );
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "claim" => {
            let Some(raw_id) = ctx.args.get(1) else {
                let usage = format!("{TICKET_PREFIX} Usage: /ticket claim <id>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let id = match parse_id(raw_id) {
                Ok(id) => id,
                Err(err) => {
                    let message = format!("{TICKET_PREFIX} {err}");
                    sink.send_message(&message);
                    return CommandResult::Error(message);
                }
            };
            match service.claim_ticket(id, actor_id(ctx), ctx.actor.name()) {
                Ok(view) => {
                    if service.config().notify_owner {
                        notify_owner(
                            server,
                            PlayerId::new(view.opener),
                            &format!(
                                "{TICKET_PREFIX} Ticket #{} was claimed by {}.",
                                view.id,
                                view.assignee_name.as_deref().unwrap_or("staff")
                            ),
                        );
                    }
                    let message = format!(
                        "{TICKET_PREFIX} Claimed ticket #{} for {}.",
                        view.id,
                        view.assignee_name.as_deref().unwrap_or("staff")
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{TICKET_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "priority" => {
            let (Some(raw_id), Some(raw_priority)) = (ctx.args.get(1), ctx.args.get(2)) else {
                let usage = format!("{TICKET_PREFIX} Usage: /ticket priority <id> <priority>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let id = match parse_id(raw_id) {
                Ok(id) => id,
                Err(err) => {
                    let message = format!("{TICKET_PREFIX} {err}");
                    sink.send_message(&message);
                    return CommandResult::Error(message);
                }
            };
            let Some(priority) = Priority::from_name(raw_priority) else {
                let message = format!("{TICKET_PREFIX} {}", TicketError::InvalidPriority);
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            match service.set_priority(id, priority) {
                Ok(view) => {
                    if service.config().notify_owner {
                        notify_owner(
                            server,
                            PlayerId::new(view.opener),
                            &format!(
                                "{TICKET_PREFIX} Ticket #{} priority is now {}.",
                                view.id,
                                view.priority.as_str()
                            ),
                        );
                    }
                    let message = format!(
                        "{TICKET_PREFIX} Set ticket #{} priority to {}.",
                        view.id,
                        view.priority.as_str()
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{TICKET_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "comment" => {
            let (Some(raw_id), Some(first)) = (ctx.args.get(1), ctx.args.get(2)) else {
                let usage = format!("{TICKET_PREFIX} Usage: /ticket comment <id> <message>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let id = match parse_id(raw_id) {
                Ok(id) => id,
                Err(err) => {
                    let message = format!("{TICKET_PREFIX} {err}");
                    sink.send_message(&message);
                    return CommandResult::Error(message);
                }
            };
            let Some(ticket) = service.view_ticket(id) else {
                let message = format!("{TICKET_PREFIX} {}", TicketError::NotFound);
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            if !can_access_ticket(ctx, server, &ticket) {
                let message = format!("{TICKET_PREFIX} You cannot comment on that ticket.");
                sink.send_message(&message);
                return CommandResult::Denied(message);
            }
            let body = ctx
                .args
                .iter()
                .skip(2)
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            if first.is_empty() {
                let message = format!("{TICKET_PREFIX} {}", TicketError::InvalidComment);
                sink.send_message(&message);
                return CommandResult::Error(message);
            }
            let staff = staff_allowed(ctx, server);
            match service.comment_ticket_at(
                id,
                actor_id(ctx),
                ctx.actor.name(),
                &body,
                staff,
                current_millis(),
            ) {
                Ok(view) => {
                    let config = service.config();
                    if staff && config.notify_owner {
                        notify_owner(
                            server,
                            PlayerId::new(view.opener),
                            &format!(
                                "{TICKET_PREFIX} Staff commented on ticket #{}: {}",
                                view.id, body
                            ),
                        );
                    } else if !staff && config.notify_staff {
                        notify_staff(
                            server,
                            &format!(
                                "{TICKET_PREFIX} {} commented on ticket #{}: {}",
                                view.opener_name, view.id, body
                            ),
                        );
                    }
                    let message = format!(
                        "{TICKET_PREFIX} Commented on ticket #{} ({} comment(s)).",
                        view.id,
                        view.comments.len()
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{TICKET_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "close" => {
            let Some(raw_id) = ctx.args.get(1) else {
                let usage = format!("{TICKET_PREFIX} Usage: /ticket close <id>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let id = match parse_id(raw_id) {
                Ok(id) => id,
                Err(err) => {
                    let message = format!("{TICKET_PREFIX} {err}");
                    sink.send_message(&message);
                    return CommandResult::Error(message);
                }
            };
            let Some(ticket) = service.view_ticket(id) else {
                let message = format!("{TICKET_PREFIX} {}", TicketError::NotFound);
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            if !can_access_ticket(ctx, server, &ticket) {
                let message = format!("{TICKET_PREFIX} You cannot close that ticket.");
                sink.send_message(&message);
                return CommandResult::Denied(message);
            }
            match service.close_ticket(id, ctx.actor.name()) {
                Ok(view) => {
                    if service.config().notify_owner {
                        notify_owner(
                            server,
                            PlayerId::new(view.opener),
                            &format!("{TICKET_PREFIX} Ticket #{} was closed.", view.id),
                        );
                    }
                    let message = format!("{TICKET_PREFIX} Closed ticket #{}.", view.id);
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{TICKET_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "reopen" => {
            let Some(raw_id) = ctx.args.get(1) else {
                let usage = format!("{TICKET_PREFIX} Usage: /ticket reopen <id>");
                sink.send_message(&usage);
                return CommandResult::Usage(usage);
            };
            let id = match parse_id(raw_id) {
                Ok(id) => id,
                Err(err) => {
                    let message = format!("{TICKET_PREFIX} {err}");
                    sink.send_message(&message);
                    return CommandResult::Error(message);
                }
            };
            let Some(ticket) = service.view_ticket(id) else {
                let message = format!("{TICKET_PREFIX} {}", TicketError::NotFound);
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            if !can_access_ticket(ctx, server, &ticket) {
                let message = format!("{TICKET_PREFIX} You cannot reopen that ticket.");
                sink.send_message(&message);
                return CommandResult::Denied(message);
            }
            match service.reopen_ticket(id, ctx.actor.name()) {
                Ok(view) => {
                    if service.config().notify_owner {
                        notify_owner(
                            server,
                            PlayerId::new(view.opener),
                            &format!("{TICKET_PREFIX} Ticket #{} was reopened.", view.id),
                        );
                    }
                    let message = format!(
                        "{TICKET_PREFIX} Reopened ticket #{} (reopen count: {}).",
                        view.id, view.reopen_count
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{TICKET_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "reload" => {
            if !staff_allowed(ctx, server) {
                let message = format!("{TICKET_PREFIX} Staff permission required.");
                sink.send_message(&message);
                return CommandResult::Denied(message);
            }
            let store = ScopedConfigStore::new(server.config(), PLUGIN_NAME);
            match service.reload_config(&store) {
                Ok(config) => {
                    let message = format!(
                        "{TICKET_PREFIX} Reloaded {CONFIG_PATH} (cooldown_ms={}, comment_cooldown_ms={}, page_size={})",
                        config.cooldown_ms, config.comment_cooldown_ms, config.page_size
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{TICKET_PREFIX} Reload failed: {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        other => {
            let message = format!("{TICKET_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&message);
            CommandResult::Usage(message)
        }
    }
}

impl Plugin for SunriseTicketsPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        let config_result = {
            let store = ctx.config();
            let loaded = load_config(&store);
            if !store.exists(CONFIG_PATH) {
                let config = TicketsConfig::default().normalized();
                save_config(&store, &config)?;
                Ok(config)
            } else {
                loaded
            }
        };
        let config = match config_result {
            Ok(config) => config,
            Err(err) => {
                ctx.logger().warn(
                    PLUGIN_NAME,
                    &format!("failed to load config, using defaults: {err}"),
                );
                TicketsConfig::default().normalized()
            }
        };
        self.service.replace_config(config);
        self.service.set_data_dir(ctx.data_dir());
        if let Err(err) = self.service.load_state() {
            ctx.logger()
                .warn(PLUGIN_NAME, &format!("failed to load state: {err}"));
        }
        let service = Arc::clone(&self.service);
        ctx.register_command(
            CommandSpec::new("ticket")
                .alias("tickets")
                .description("Create and manage player support tickets")
                .usage(
                    "/ticket <create|list|search|view|claim|priority|comment|close|reopen|reload>",
                )
                .subcommand(
                    CommandSpec::new("create")
                        .arg(ArgSpec::required("subject"))
                        .arg(ArgSpec::required("message").with_type(ArgumentType::GreedyString)),
                )
                .subcommand(
                    CommandSpec::new("list")
                        .arg(ArgSpec::optional("status"))
                        .arg(ArgSpec::optional("page")),
                )
                .subcommand(
                    CommandSpec::new("search")
                        .arg(ArgSpec::required("query").with_type(ArgumentType::GreedyString)),
                )
                .subcommand(CommandSpec::new("view").arg(ArgSpec::required("id")))
                .subcommand(
                    CommandSpec::new("claim")
                        .permission(STAFF_PERMISSION)
                        .arg(ArgSpec::required("id")),
                )
                .subcommand(
                    CommandSpec::new("priority")
                        .permission(STAFF_PERMISSION)
                        .arg(ArgSpec::required("id"))
                        .arg(ArgSpec::required("priority")),
                )
                .subcommand(
                    CommandSpec::new("comment")
                        .arg(ArgSpec::required("id"))
                        .arg(ArgSpec::required("message").with_type(ArgumentType::GreedyString)),
                )
                .subcommand(CommandSpec::new("close").arg(ArgSpec::required("id")))
                .subcommand(CommandSpec::new("reopen").arg(ArgSpec::required("id")))
                .subcommand(CommandSpec::new("reload").permission(STAFF_PERMISSION)),
            Box::new(move |command_ctx, server, sink| {
                handle_ticket_command(&service, command_ctx, server, sink)
            }),
        )?;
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
#[allow(clippy::unwrap_used, clippy::expect_used)]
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

    fn player(id: u128) -> PlayerId {
        PlayerId::new(id)
    }

    #[test]
    fn validation_limits_and_parsing() {
        let service = TicketService::new();
        assert_eq!(
            service.create_ticket(player(1), "Steve", "", "body", Priority::Normal),
            Err(TicketError::InvalidSubject)
        );
        assert_eq!(
            service.create_ticket(player(1), "Steve", "subject", " ", Priority::Normal),
            Err(TicketError::InvalidBody)
        );
        assert_eq!(Priority::from_name("urgent"), Some(Priority::Urgent));
        assert_eq!(Priority::from_name("bogus"), None);
        assert_eq!(
            TicketStatus::from_name("in_progress"),
            Some(TicketStatus::Claimed)
        );
        assert_eq!(TicketStatus::from_name("bogus"), None);

        for index in 1..=MAX_OPEN_PER_PLAYER {
            ok(service.create_ticket(
                player(1),
                "Steve",
                &format!("ticket {index}"),
                "body",
                Priority::Normal,
            ));
        }
        assert_eq!(
            service.create_ticket(player(1), "Steve", "one more", "body", Priority::Normal),
            Err(TicketError::TooManyOpenTickets)
        );
        ok(service.create_ticket(player(2), "Alex", "other", "body", Priority::Normal));
        let first = ok(service.close_ticket(1, "Steve"));
        assert_eq!(first.status, TicketStatus::Closed);
        ok(service.create_ticket(player(1), "Steve", "after close", "body", Priority::Normal));
    }

    #[test]
    fn ticket_lifecycle_claim_comment_close_reopen() {
        let service = TicketService::new();
        let ticket = ok(service.create_ticket(
            player(1),
            "Steve",
            "Cannot break blocks",
            "Breaking blocks does nothing in the hub.",
            Priority::Normal,
        ));
        assert_eq!(ticket.id, 1);
        assert_eq!(ticket.status, TicketStatus::Open);
        assert_eq!(ticket.priority, Priority::Normal);
        assert!(ticket.assignee.is_none());

        let escalated = ok(service.set_priority(1, Priority::Urgent));
        assert_eq!(escalated.priority, Priority::Urgent);
        let owner_comment =
            ok(service.comment_ticket(1, player(1), "Steve", "Still broken.", false));
        assert_eq!(owner_comment.comments.len(), 1);
        assert!(!owner_comment.comments[0].staff);
        let staff_comment =
            ok(service.comment_ticket(1, player(9), "Alex", "Looking into it.", true));
        assert_eq!(staff_comment.comments.len(), 2);
        assert!(staff_comment.comments[1].staff);
        assert_eq!(
            service.comment_ticket(1, player(1), "Steve", "   ", false),
            Err(TicketError::InvalidComment)
        );

        let claimed = ok(service.claim_ticket(1, player(9), "Alex"));
        assert_eq!(claimed.status, TicketStatus::Claimed);
        assert_eq!(claimed.assignee, Some(9));
        assert_eq!(claimed.assignee_name.as_deref(), Some("Alex"));
        assert_eq!(
            service.claim_ticket(1, player(10), "Dana"),
            Err(TicketError::AlreadyClaimed)
        );
        ok(service.claim_ticket(1, player(9), "Alex"));

        let closed = ok(service.close_ticket(1, "Alex"));
        assert_eq!(closed.status, TicketStatus::Closed);
        assert_eq!(closed.closed_by.as_deref(), Some("Alex"));
        assert_eq!(
            service.close_ticket(1, "Alex"),
            Err(TicketError::AlreadyClosed)
        );
        assert_eq!(
            service.comment_ticket(1, player(1), "Steve", "Hello?", false),
            Err(TicketError::TicketClosed)
        );
        assert_eq!(
            service.claim_ticket(1, player(9), "Alex"),
            Err(TicketError::TicketClosed)
        );

        let reopened = ok(service.reopen_ticket(1, "Steve"));
        assert_eq!(reopened.status, TicketStatus::Open);
        assert!(reopened.assignee.is_none());
        assert!(reopened.closed_by.is_none());
        assert_eq!(reopened.reopen_count, 1);
        assert_eq!(
            service.reopen_ticket(1, "Steve"),
            Err(TicketError::NotClosed)
        );
        ok(service.comment_ticket(1, player(1), "Steve", "Thanks.", false));
        assert_eq!(service.view_ticket(99), None);
        assert_eq!(
            service.set_priority(99, Priority::Low),
            Err(TicketError::NotFound)
        );
        assert_eq!(service.close_ticket(99, "x"), Err(TicketError::NotFound));
        assert_eq!(service.reopen_ticket(99, "x"), Err(TicketError::NotFound));
    }

    #[test]
    fn list_sorting_player_filter_and_panel_redaction() {
        let service = TicketService::new();
        ok(service.create_ticket(
            player(1),
            "SecretPlayerName",
            "SecretSubjectOne",
            "SecretBodyWord",
            Priority::Low,
        ));
        ok(service.create_ticket(player(2), "Alex", "SubjectTwo", "Body", Priority::Normal));
        ok(service.create_ticket(
            player(1),
            "SecretPlayerName",
            "SubjectThree",
            "Body",
            Priority::High,
        ));
        ok(service.create_ticket(
            player(2),
            "Alex",
            "SecretSubjectFour",
            "Body",
            Priority::Urgent,
        ));
        ok(service.claim_ticket(1, player(9), "Alex"));
        ok(service.close_ticket(2, "Alex"));

        let all = service.list_tickets();
        let ids: Vec<u64> = all.iter().map(|summary| summary.id).collect();
        assert_eq!(ids, vec![4, 3, 1, 2]);
        let mine = service.list_tickets_for_player(player(1));
        let mine_ids: Vec<u64> = mine.iter().map(|summary| summary.id).collect();
        assert_eq!(mine_ids, vec![3, 1]);

        let snapshot = service.panel_snapshot();
        assert_eq!(snapshot.plugin, PLUGIN_NAME);
        assert_eq!(snapshot.total_tickets, 4);
        assert_eq!(snapshot.open_tickets, 2);
        assert_eq!(snapshot.claimed_tickets, 1);
        assert_eq!(snapshot.closed_tickets, 1);
        assert_eq!(snapshot.urgent_tickets, 1);
        assert_eq!(snapshot.high_tickets, 1);
        assert_eq!(snapshot.normal_tickets, 1);
        assert_eq!(snapshot.low_tickets, 1);
        let json = service.panel_snapshot_json();
        let value: serde_json::Value = ok(serde_json::from_str(&json));
        assert_eq!(value["plugin"], PLUGIN_NAME);
        assert_eq!(value["total_tickets"], 4);
        for secret in [
            "SecretPlayerName",
            "SecretSubjectOne",
            "SecretSubjectFour",
            "SecretBodyWord",
        ] {
            assert!(!json.contains(secret));
        }
        let descriptor = format!("{:?}", service.panel_descriptor());
        for secret in ["SecretPlayerName", "SecretSubjectOne", "SecretBodyWord"] {
            assert!(!descriptor.contains(secret));
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sunrise-tickets-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn crash_restart_restores_tickets_comments_and_ids() {
        let dir = temp_dir("restart");
        let service = TicketService::new();
        service.set_data_dir(dir.clone());
        ok(service.create_ticket(
            player(1),
            "Steve",
            "Cannot break blocks",
            "Breaking blocks does nothing.",
            Priority::High,
        ));
        ok(service.comment_ticket(1, player(9), "Alex", "Looking into it.", true));
        ok(service.claim_ticket(1, player(9), "Alex"));
        service.persist_state().expect("persist");

        let restarted = TicketService::new();
        restarted.set_data_dir(dir.clone());
        assert!(ok(restarted.load_state()));
        let view = ok(restarted.view_ticket(1).ok_or("missing ticket"));
        assert_eq!(view.subject, "Cannot break blocks");
        assert_eq!(view.priority, Priority::High);
        assert_eq!(view.status, TicketStatus::Claimed);
        assert_eq!(view.comments.len(), 1);
        assert_eq!(view.assignee, Some(9));
        let next = ok(restarted.create_ticket(player(2), "Alex", "next", "body", Priority::Low));
        assert_eq!(next.id, 2);
        assert_eq!(restarted.panel_snapshot().total_comments, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pagination_search_and_filters() {
        let service = TicketService::new();
        for index in 0..5 {
            let player_id = if index % 2 == 0 { player(1) } else { player(2) };
            ok(service.create_ticket(
                player_id,
                "Player",
                &format!("subject {index} crash"),
                if index == 4 {
                    "needle body"
                } else {
                    "plain body"
                },
                if index == 0 {
                    Priority::Urgent
                } else {
                    Priority::Normal
                },
            ));
        }
        let first = service.list_tickets_page(None, None, "", 0, 2);
        assert_eq!(first.total, 5);
        assert_eq!(first.pages, 3);
        assert_eq!(first.tickets.len(), 2);
        assert_eq!(first.tickets[0].id, 1);
        assert_eq!(first.tickets[1].id, 5);
        let last = service.list_tickets_page(None, None, "", 99, 2);
        assert_eq!(last.page, 2);
        assert_eq!(last.tickets.len(), 1);
        assert_eq!(last.tickets[0].id, 2);
        let search = service.list_tickets_page(None, None, "needle", 0, 10);
        assert_eq!(search.total, 1);
        assert_eq!(search.tickets[0].id, 5);
        let mine = service.list_tickets_page(Some(player(1)), None, "", 0, 10);
        assert_eq!(mine.total, 3);
        assert!(mine.tickets.iter().all(|ticket| ticket.opener == 1));
        let urgent = service.list_tickets_page(None, Some(TicketStatus::Closed), "", 0, 10);
        assert_eq!(urgent.total, 0);
        let empty = service.list_tickets_page(None, None, "", 0, 10);
        assert_eq!(empty.page, 0);
        assert_eq!(empty.pages, 1);
    }

    #[test]
    fn cooldowns_apply_to_creation_and_comments() {
        let service = TicketService::new();
        service.replace_config(TicketsConfig {
            cooldown_ms: 1_000,
            comment_cooldown_ms: 500,
            ..TicketsConfig::default()
        });
        ok(service.create_ticket_at(player(1), "Steve", "first", "body", Priority::Normal, 100));
        assert_eq!(
            service.create_ticket_at(player(1), "Steve", "second", "body", Priority::Normal, 500,),
            Err(TicketError::CooldownActive)
        );
        ok(service.create_ticket_at(
            player(1),
            "Steve",
            "second",
            "body",
            Priority::Normal,
            1_100,
        ));
        ok(service.comment_ticket_at(1, player(1), "Steve", "hello", false, 2_000));
        assert_eq!(
            service.comment_ticket_at(1, player(1), "Steve", "again", false, 2_200),
            Err(TicketError::CooldownActive)
        );
        ok(service.comment_ticket_at(1, player(1), "Steve", "again", false, 2_500));
    }

    #[test]
    fn staff_and_owner_notifications_are_delivered() {
        use sunrise_plugin_sdk::live_host::LiveServerHost;
        use sunrise_plugin_sdk::player::MockPlayer;
        use sunrise_plugin_sdk::spatial::Location;

        let mut host = LiveServerHost::new();
        let world = ok(sunrise_plugin_sdk::identity::WorldId::new("overworld"));
        host.server_mut().add_player(MockPlayer::new(
            player(9),
            "Staff",
            Location::at(world.clone(), 0.0, 64.0, 0.0),
        ));
        host.server_mut().add_player(MockPlayer::new(
            player(1),
            "Steve",
            Location::at(world, 0.0, 64.0, 0.0),
        ));
        let staff_notified = notify_staff(&mut host, "[Tickets] New ticket #1");
        assert_eq!(staff_notified, 2);
        assert!(notify_owner(
            &mut host,
            player(1),
            "[Tickets] Your ticket changed"
        ));
        let staff_view = ok(host.server().mock_player(player(9)).ok_or("missing"));
        assert!(
            staff_view
                .sent_components()
                .iter()
                .any(|c| c.to_plain_text().contains("New ticket #1"))
        );
        let owner_view = ok(host.server().mock_player(player(1)).ok_or("missing"));
        assert!(
            owner_view
                .sent_components()
                .iter()
                .any(|c| c.to_plain_text().contains("Your ticket changed"))
        );
    }

    #[test]
    fn config_round_trip_is_normalized() {
        use sunrise_plugin_sdk::config::MemoryConfigStore;

        let store = MemoryConfigStore::new();
        let config = TicketsConfig {
            cooldown_ms: 999_999,
            comment_cooldown_ms: 1,
            page_size: 0,
            notify_staff: false,
            notify_owner: true,
        };
        let normalized = config.clone().normalized();
        assert_eq!(normalized.cooldown_ms, 600_000);
        assert_eq!(normalized.page_size, 1);
        ok(save_config(&store, &config));
        assert_eq!(ok(load_config(&store)), normalized);
    }

    #[test]
    fn lifecycle() {
        let dir = temp_dir("lifecycle");
        let mut host = LiveServerHost::new();
        host.server_mut().set_data_dir(dir.clone());
        let mut manager = PluginManager::new();
        assert!(
            manager
                .register(Box::new(SunriseTicketsPlugin::new()))
                .is_ok()
        );
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }
}
