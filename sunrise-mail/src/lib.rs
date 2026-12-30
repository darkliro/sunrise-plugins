#![forbid(unsafe_code)]
//! `sunrise-mail`: offline player mail inbox and periodic server announcements.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use sunrise_plugin_sdk::admin_panel::{PanelDescriptor, PanelWidget};
use sunrise_plugin_sdk::command::{ArgSpec, CommandContext, CommandSpec};
use sunrise_plugin_sdk::component::Component;
use sunrise_plugin_sdk::error::SdkResult;
use sunrise_plugin_sdk::event::EventPriority;
use sunrise_plugin_sdk::events::player::PlayerJoinEvent;
use sunrise_plugin_sdk::identity::PlayerId;
use sunrise_plugin_sdk::plugin::{ApiVersion, CommandResult, PluginMeta};
use sunrise_plugin_sdk::prelude::{Plugin, PluginContext};

pub const PLUGIN_NAME: &str = "sunrise-mail";
pub const COMMAND_NAME: &str = "mail";
pub const ANNOUNCE_COMMAND: &str = "announce";
pub const MAIL_PREFIX: &str = "[Mail]";
pub const ADMIN_PERMISSION: &str = "sunrise.mail.admin";
pub const MAX_INBOX: usize = 100;
pub const MAX_SUBJECT_LEN: usize = 64;
pub const MAX_BODY_LEN: usize = 1024;
pub const MAX_ANNOUNCEMENTS: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MailError {
    SelfMail,
    EmptyBody,
    BodyTooLong,
    SubjectTooLong,
    InboxFull,
    MailNotFound,
    EmptyAnnouncement,
    AnnouncementTooLong,
    InvalidInterval,
    AnnouncementNotFound,
    TooManyAnnouncements,
}

impl fmt::Display for MailError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SelfMail => f.write_str("you cannot send mail to yourself"),
            Self::EmptyBody => f.write_str("mail body cannot be empty"),
            Self::BodyTooLong => write!(f, "mail body exceeds {MAX_BODY_LEN} characters"),
            Self::SubjectTooLong => write!(f, "mail subject exceeds {MAX_SUBJECT_LEN} characters"),
            Self::InboxFull => f.write_str("recipient inbox is full"),
            Self::MailNotFound => f.write_str("mail was not found in your inbox"),
            Self::EmptyAnnouncement => f.write_str("announcement text cannot be empty"),
            Self::AnnouncementTooLong => {
                write!(f, "announcement text exceeds {MAX_BODY_LEN} characters")
            }
            Self::InvalidInterval => f.write_str("announcement interval must be at least 1 second"),
            Self::AnnouncementNotFound => f.write_str("announcement was not found"),
            Self::TooManyAnnouncements => f.write_str("too many announcements configured"),
        }
    }
}

impl std::error::Error for MailError {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MailSummary {
    pub id: u64,
    pub from: PlayerId,
    pub from_name: String,
    pub subject: String,
    pub read: bool,
    pub sent_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MailView {
    pub id: u64,
    pub from: PlayerId,
    pub from_name: String,
    pub subject: String,
    pub body: String,
    pub read: bool,
    pub sent_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AnnouncementView {
    pub id: u64,
    pub text: String,
    pub interval_secs: u64,
    pub next_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct StoredMail {
    id: u64,
    from: PlayerId,
    from_name: String,
    subject: String,
    body: String,
    read: bool,
    sent_at_ms: u64,
}

impl StoredMail {
    fn summary(&self) -> MailSummary {
        MailSummary {
            id: self.id,
            from: self.from,
            from_name: self.from_name.clone(),
            subject: self.subject.clone(),
            read: self.read,
            sent_at_ms: self.sent_at_ms,
        }
    }

    fn view(&self) -> MailView {
        MailView {
            id: self.id,
            from: self.from,
            from_name: self.from_name.clone(),
            subject: self.subject.clone(),
            body: self.body.clone(),
            read: self.read,
            sent_at_ms: self.sent_at_ms,
        }
    }
}

struct StoredAnnouncement {
    id: u64,
    text: String,
    interval_secs: u64,
    next_at_ms: u64,
}

struct ServiceState {
    inboxes: BTreeMap<PlayerId, Vec<StoredMail>>,
    announcements: Vec<StoredAnnouncement>,
    next_mail_id: u64,
    next_announcement_id: u64,
    mail_sent: u64,
    mail_read: u64,
    mail_cleared: u64,
    announcements_sent: u64,
    revision: u64,
}

pub struct MailService {
    state: Mutex<ServiceState>,
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl MailService {
    #[must_use]
    pub fn new() -> Self {
        Self::with_clock(Arc::new(system_clock_millis))
    }

    #[must_use]
    pub fn with_clock(clock: Arc<dyn Fn() -> u64 + Send + Sync>) -> Self {
        Self {
            state: Mutex::new(ServiceState {
                inboxes: BTreeMap::new(),
                announcements: Vec::new(),
                next_mail_id: 1,
                next_announcement_id: 1,
                mail_sent: 0,
                mail_read: 0,
                mail_cleared: 0,
                announcements_sent: 0,
                revision: 0,
            }),
            clock,
        }
    }

    fn lock(&self) -> MutexGuard<'_, ServiceState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn now(&self) -> u64 {
        (self.clock)()
    }

    pub fn send_mail(
        &self,
        from: PlayerId,
        from_name: &str,
        to: PlayerId,
        subject: &str,
        body: &str,
    ) -> Result<MailView, MailError> {
        if from == to {
            return Err(MailError::SelfMail);
        }
        let trimmed_subject = subject.trim();
        if trimmed_subject.chars().count() > MAX_SUBJECT_LEN {
            return Err(MailError::SubjectTooLong);
        }
        let subject = if trimmed_subject.is_empty() {
            "(no subject)".to_owned()
        } else {
            trimmed_subject.to_owned()
        };
        let trimmed_body = body.trim();
        if trimmed_body.is_empty() {
            return Err(MailError::EmptyBody);
        }
        if trimmed_body.chars().count() > MAX_BODY_LEN {
            return Err(MailError::BodyTooLong);
        }
        let now = self.now();
        let mut state = self.lock();
        if state
            .inboxes
            .get(&to)
            .is_some_and(|inbox| inbox.len() >= MAX_INBOX)
        {
            return Err(MailError::InboxFull);
        }
        let id = state.next_mail_id;
        state.next_mail_id = state.next_mail_id.saturating_add(1);
        let mail = StoredMail {
            id,
            from,
            from_name: from_name.to_owned(),
            subject,
            body: trimmed_body.to_owned(),
            read: false,
            sent_at_ms: now,
        };
        let view = mail.view();
        state.inboxes.entry(to).or_default().push(mail);
        state.mail_sent = state.mail_sent.saturating_add(1);
        state.revision = state.revision.saturating_add(1);
        Ok(view)
    }

    #[must_use]
    pub fn inbox(&self, player: PlayerId) -> Vec<MailSummary> {
        self.lock()
            .inboxes
            .get(&player)
            .map(|inbox| inbox.iter().map(StoredMail::summary).collect())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn unread_count(&self, player: PlayerId) -> usize {
        self.lock()
            .inboxes
            .get(&player)
            .map(|inbox| inbox.iter().filter(|mail| !mail.read).count())
            .unwrap_or(0)
    }

    pub fn read_mail(&self, player: PlayerId, id: u64) -> Result<MailView, MailError> {
        let mut state = self.lock();
        let (view, newly_read) = {
            let mail = state
                .inboxes
                .get_mut(&player)
                .and_then(|inbox| inbox.iter_mut().find(|mail| mail.id == id))
                .ok_or(MailError::MailNotFound)?;
            let newly_read = !mail.read;
            mail.read = true;
            (mail.view(), newly_read)
        };
        if newly_read {
            state.mail_read = state.mail_read.saturating_add(1);
        }
        state.revision = state.revision.saturating_add(1);
        Ok(view)
    }

    pub fn clear_inbox(&self, player: PlayerId) -> usize {
        let mut state = self.lock();
        let removed = state
            .inboxes
            .remove(&player)
            .map(|inbox| inbox.len())
            .unwrap_or(0);
        if removed > 0 {
            state.mail_cleared = state.mail_cleared.saturating_add(removed as u64);
            state.revision = state.revision.saturating_add(1);
        }
        removed
    }

    pub fn add_announcement(
        &self,
        text: &str,
        interval_secs: u64,
    ) -> Result<AnnouncementView, MailError> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(MailError::EmptyAnnouncement);
        }
        if trimmed.chars().count() > MAX_BODY_LEN {
            return Err(MailError::AnnouncementTooLong);
        }
        if interval_secs == 0 {
            return Err(MailError::InvalidInterval);
        }
        let now = self.now();
        let mut state = self.lock();
        if state.announcements.len() >= MAX_ANNOUNCEMENTS {
            return Err(MailError::TooManyAnnouncements);
        }
        let id = state.next_announcement_id;
        state.next_announcement_id = state.next_announcement_id.saturating_add(1);
        let announcement = StoredAnnouncement {
            id,
            text: trimmed.to_owned(),
            interval_secs,
            next_at_ms: now.saturating_add(interval_secs.saturating_mul(1_000)),
        };
        let view = AnnouncementView {
            id: announcement.id,
            text: announcement.text.clone(),
            interval_secs: announcement.interval_secs,
            next_at_ms: announcement.next_at_ms,
        };
        state.announcements.push(announcement);
        state.revision = state.revision.saturating_add(1);
        Ok(view)
    }

    pub fn remove_announcement(&self, id: u64) -> Result<(), MailError> {
        let mut state = self.lock();
        let before = state.announcements.len();
        state
            .announcements
            .retain(|announcement| announcement.id != id);
        if state.announcements.len() == before {
            return Err(MailError::AnnouncementNotFound);
        }
        state.revision = state.revision.saturating_add(1);
        Ok(())
    }

    #[must_use]
    pub fn list_announcements(&self) -> Vec<AnnouncementView> {
        self.lock()
            .announcements
            .iter()
            .map(|announcement| AnnouncementView {
                id: announcement.id,
                text: announcement.text.clone(),
                interval_secs: announcement.interval_secs,
                next_at_ms: announcement.next_at_ms,
            })
            .collect()
    }

    /// Returns announcement texts that are due at `now_ms` and advances each schedule.
    pub fn due_announcements(&self, now_ms: u64) -> Vec<String> {
        let mut state = self.lock();
        let mut due = Vec::new();
        for announcement in &mut state.announcements {
            if now_ms >= announcement.next_at_ms {
                due.push(announcement.text.clone());
                let interval_ms = announcement.interval_secs.saturating_mul(1_000);
                announcement.next_at_ms = now_ms.saturating_add(interval_ms);
            }
        }
        if !due.is_empty() {
            state.announcements_sent = state.announcements_sent.saturating_add(due.len() as u64);
            state.revision = state.revision.saturating_add(1);
        }
        due
    }

    #[must_use]
    pub fn total_inbox_count(&self) -> usize {
        self.lock().inboxes.values().map(Vec::len).sum()
    }

    #[must_use]
    pub fn panel_snapshot(&self) -> MailPanelSnapshot {
        let state = self.lock();
        let total_mail: usize = state.inboxes.values().map(Vec::len).sum();
        let unread_mail: usize = state
            .inboxes
            .values()
            .flat_map(|inbox| inbox.iter())
            .filter(|mail| !mail.read)
            .count();
        MailPanelSnapshot {
            plugin: PLUGIN_NAME.to_owned(),
            mailboxes: state.inboxes.len(),
            total_mail,
            unread_mail,
            mail_sent: state.mail_sent,
            mail_read: state.mail_read,
            mail_cleared: state.mail_cleared,
            announcements: state.announcements.len(),
            announcements_sent: state.announcements_sent,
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
        let announcements: Vec<String> = if state.announcements.is_empty() {
            vec!["no scheduled announcements".to_owned()]
        } else {
            state
                .announcements
                .iter()
                .map(|announcement| {
                    format!(
                        "#{} every {}s: {}",
                        announcement.id, announcement.interval_secs, announcement.text
                    )
                })
                .collect()
        };
        PanelDescriptor::new(PLUGIN_NAME, Component::text("Sunrise Mail"))
            .with_revision(state.revision)
            .with_widgets(vec![
                PanelWidget::metric("mailboxes", snapshot.mailboxes as f64),
                PanelWidget::metric("total_mail", snapshot.total_mail as f64),
                PanelWidget::metric("unread_mail", snapshot.unread_mail as f64),
                PanelWidget::metric("announcements", snapshot.announcements as f64),
                PanelWidget::metric("announcements_sent", snapshot.announcements_sent as f64),
                PanelWidget::log(announcements),
            ])
    }
}

impl Default for MailService {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MailPanelSnapshot {
    pub plugin: String,
    pub mailboxes: usize,
    pub total_mail: usize,
    pub unread_mail: usize,
    pub mail_sent: u64,
    pub mail_read: u64,
    pub mail_cleared: u64,
    pub announcements: usize,
    pub announcements_sent: u64,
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

pub struct SunriseMailPlugin {
    meta: PluginMeta,
    service: Arc<MailService>,
}

impl SunriseMailPlugin {
    #[must_use]
    pub fn new() -> Self {
        Self::with_service(Arc::new(MailService::new()))
    }

    #[must_use]
    pub fn with_service(service: Arc<MailService>) -> Self {
        Self {
            meta: plugin_meta(),
            service,
        }
    }

    #[must_use]
    pub fn service(&self) -> Arc<MailService> {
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

impl Default for SunriseMailPlugin {
    fn default() -> Self {
        Self::new()
    }
}

fn register_commands(ctx: &mut PluginContext<'_>, service: Arc<MailService>) -> SdkResult<()> {
    let mail_service = Arc::clone(&service);
    ctx.register_command(
        CommandSpec::new(COMMAND_NAME)
            .description("Offline player mail inbox and sending")
            .usage("/mail <subcommand:choice>")
            .subcommand(CommandSpec::new("inbox"))
            .subcommand(
                CommandSpec::new("send")
                    .arg(
                        ArgSpec::required("player")
                            .with_type(sunrise_plugin_sdk::brigadier::ArgumentType::Word),
                    )
                    .arg(
                        ArgSpec::required("message")
                            .with_type(sunrise_plugin_sdk::brigadier::ArgumentType::GreedyString),
                    ),
            )
            .subcommand(CommandSpec::new("read").arg(ArgSpec::required("id")))
            .subcommand(CommandSpec::new("clear")),
        Box::new(move |command_ctx, server, sink| {
            handle_mail_command(&mail_service, command_ctx, server, sink)
        }),
    )?;
    let announce_service = Arc::clone(&service);
    ctx.register_command(
        CommandSpec::new(ANNOUNCE_COMMAND)
            .permission(ADMIN_PERMISSION)
            .description("Manage periodic server announcements")
            .usage("/announce <subcommand:choice>")
            .subcommand(CommandSpec::new("list"))
            .subcommand(
                CommandSpec::new("add")
                    .arg(ArgSpec::required("interval_seconds").with_type(
                        sunrise_plugin_sdk::brigadier::ArgumentType::Integer {
                            min: 1,
                            max: 86_400,
                        },
                    ))
                    .arg(
                        ArgSpec::required("text")
                            .with_type(sunrise_plugin_sdk::brigadier::ArgumentType::GreedyString),
                    ),
            )
            .subcommand(CommandSpec::new("remove").arg(ArgSpec::required("id"))),
        Box::new(move |command_ctx, _server, sink| {
            handle_announce_command(&announce_service, command_ctx, sink)
        }),
    )?;
    Ok(())
}

fn resolve_player(
    server: &dyn sunrise_plugin_sdk::prelude::ServerContext,
    raw: &str,
) -> Option<PlayerId> {
    server
        .player_by_name(raw)
        .or_else(|| server.offline_player_by_name(raw).map(|player| player.id()))
}

fn handle_mail_command(
    service: &MailService,
    ctx: &CommandContext<'_>,
    server: &mut dyn sunrise_plugin_sdk::prelude::ServerContext,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    let Some(sub) = ctx.args.first().map(String::as_str) else {
        let usage = "[Mail] Usage: /mail <inbox|send|read|clear>";
        sink.send_message(usage);
        return CommandResult::Usage(usage.to_owned());
    };
    let Some(player) = ctx.actor.player_id() else {
        let message = format!("{MAIL_PREFIX} Player-only command.");
        sink.send_message(&message);
        return CommandResult::Error(message);
    };
    match sub {
        "inbox" => {
            let inbox = service.inbox(player);
            if inbox.is_empty() {
                let message = format!("{MAIL_PREFIX} Your inbox is empty.");
                sink.send_message(&message);
                return CommandResult::Ok(Some(message));
            }
            let lines: Vec<String> = inbox
                .iter()
                .map(|mail| {
                    format!(
                        "#{} [{}] {} {}",
                        mail.id,
                        if mail.read { "read" } else { "unread" },
                        mail.from_name,
                        mail.subject
                    )
                })
                .collect();
            let message = format!("{MAIL_PREFIX} Inbox: {}", lines.join(" | "));
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        "send" => {
            let (Some(raw_target), Some(first)) = (ctx.args.get(1), ctx.args.get(2)) else {
                let usage = "/mail send <player:word> <message:greedy>";
                sink.send_message(usage);
                return CommandResult::Usage(usage.to_owned());
            };
            let Some(target) = resolve_player(server, raw_target) else {
                let message = format!("{MAIL_PREFIX} Player '{raw_target}' was not found.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let body = ctx
                .args
                .iter()
                .skip(2)
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            if first.is_empty() {
                let message = format!("{MAIL_PREFIX} {}", MailError::EmptyBody);
                sink.send_message(&message);
                return CommandResult::Error(message);
            }
            match service.send_mail(player, ctx.actor.name(), target, "Mail", &body) {
                Ok(_) => {
                    let message = format!("{MAIL_PREFIX} Mail sent to {raw_target}.");
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{MAIL_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "read" => {
            let Some(raw_id) = ctx.args.get(1) else {
                return CommandResult::Usage("/mail read <id:int>".to_owned());
            };
            let Ok(id) = raw_id.parse::<u64>() else {
                let message = format!("{MAIL_PREFIX} Invalid mail id.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            match service.read_mail(player, id) {
                Ok(mail) => {
                    let message = format!(
                        "{MAIL_PREFIX} #{} from {}: {}",
                        mail.id, mail.from_name, mail.body
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{MAIL_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        "clear" => {
            let removed = service.clear_inbox(player);
            let message = format!("{MAIL_PREFIX} Cleared {removed} mail message(s).");
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        other => {
            let message = format!("{MAIL_PREFIX} Unknown subcommand '{other}'.");
            sink.send_message(&message);
            CommandResult::Usage(message)
        }
    }
}

fn handle_announce_command(
    service: &MailService,
    ctx: &CommandContext<'_>,
    sink: &mut dyn sunrise_plugin_sdk::actor::MessageSink,
) -> CommandResult {
    match ctx.args.first().map(String::as_str) {
        Some("list") => {
            let announcements = service.list_announcements();
            let message = if announcements.is_empty() {
                format!("{MAIL_PREFIX} No announcements configured.")
            } else {
                let lines: Vec<String> = announcements
                    .iter()
                    .map(|announcement| {
                        format!(
                            "#{} every {}s: {}",
                            announcement.id, announcement.interval_secs, announcement.text
                        )
                    })
                    .collect();
                format!("{MAIL_PREFIX} Announcements: {}", lines.join(" | "))
            };
            sink.send_message(&message);
            CommandResult::Ok(Some(message))
        }
        Some("add") => {
            let (Some(raw_interval), Some(_text)) = (ctx.args.get(1), ctx.args.get(2)) else {
                return CommandResult::Usage(
                    "/announce add <interval_seconds:int> <text:greedy>".to_owned(),
                );
            };
            let Ok(interval_secs) = raw_interval.parse::<u64>() else {
                let message = format!("{MAIL_PREFIX} {}", MailError::InvalidInterval);
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            let full_text = ctx
                .args
                .iter()
                .skip(2)
                .cloned()
                .collect::<Vec<_>>()
                .join(" ");
            match service.add_announcement(&full_text, interval_secs) {
                Ok(view) => {
                    let message = format!(
                        "{MAIL_PREFIX} Announcement #{} scheduled every {}s.",
                        view.id, view.interval_secs
                    );
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{MAIL_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        Some("remove") => {
            let Some(raw_id) = ctx.args.get(1) else {
                return CommandResult::Usage("/announce remove <id:int>".to_owned());
            };
            let Ok(id) = raw_id.parse::<u64>() else {
                let message = format!("{MAIL_PREFIX} Invalid announcement id.");
                sink.send_message(&message);
                return CommandResult::Error(message);
            };
            match service.remove_announcement(id) {
                Ok(()) => {
                    let message = format!("{MAIL_PREFIX} Removed announcement #{id}.");
                    sink.send_message(&message);
                    CommandResult::Ok(Some(message))
                }
                Err(err) => {
                    let message = format!("{MAIL_PREFIX} {err}");
                    sink.send_message(&message);
                    CommandResult::Error(message)
                }
            }
        }
        _ => {
            let message = format!("{MAIL_PREFIX} Usage: /announce <list|add|remove>");
            sink.send_message(&message);
            CommandResult::Usage(message)
        }
    }
}

fn register_events(ctx: &mut PluginContext<'_>, service: Arc<MailService>) {
    ctx.subscribe::<PlayerJoinEvent>(EventPriority::Normal, move |_event, server| {
        let due = service.due_announcements(system_clock_millis());
        for line in due {
            server.broadcast(&Component::text(format!("[Announcement] {line}")));
        }
    });
}

impl Plugin for SunriseMailPlugin {
    fn meta(&self) -> &PluginMeta {
        &self.meta
    }

    fn on_enable(&mut self, ctx: &mut PluginContext<'_>) -> SdkResult<()> {
        register_commands(ctx, Arc::clone(&self.service))?;
        register_events(ctx, Arc::clone(&self.service));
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
    use std::sync::atomic::{AtomicU64, Ordering};
    use sunrise_plugin_sdk::live_host::LiveServerHost;
    use sunrise_plugin_sdk::manager::{PluginManager, PluginState};

    fn ok<T, E: fmt::Display>(result: Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("unexpected error: {err}"),
        }
    }

    #[test]
    fn mail_send_read_and_clear() {
        let service = MailService::new();
        let alice = PlayerId::new(1);
        let bob = PlayerId::new(2);
        assert_eq!(
            service.send_mail(alice, "Alice", alice, "hi", "self"),
            Err(MailError::SelfMail)
        );
        assert_eq!(
            service.send_mail(alice, "Alice", bob, "hi", "   "),
            Err(MailError::EmptyBody)
        );
        let mail = ok(service.send_mail(alice, "Alice", bob, "Welcome", "Enjoy the server"));
        assert_eq!(mail.subject, "Welcome");
        assert_eq!(service.unread_count(bob), 1);
        let inbox = service.inbox(bob);
        assert_eq!(inbox.len(), 1);
        assert!(!inbox[0].read);
        let read = ok(service.read_mail(bob, mail.id));
        assert_eq!(read.body, "Enjoy the server");
        assert_eq!(service.unread_count(bob), 0);
        assert_eq!(service.read_mail(bob, 999), Err(MailError::MailNotFound));
        assert_eq!(service.clear_inbox(bob), 1);
        assert!(service.inbox(bob).is_empty());
    }

    #[test]
    fn announcement_schedule_and_snapshot() {
        let now = Arc::new(AtomicU64::new(1_000));
        let clock_now = Arc::clone(&now);
        let service = MailService::with_clock(Arc::new(move || clock_now.load(Ordering::SeqCst)));
        assert_eq!(
            service.add_announcement("  ", 10),
            Err(MailError::EmptyAnnouncement)
        );
        assert_eq!(
            service.add_announcement("hello", 0),
            Err(MailError::InvalidInterval)
        );
        let view = ok(service.add_announcement("Server restart soon", 60));
        assert_eq!(view.id, 1);
        assert!(service.due_announcements(1_000).is_empty());
        now.store(61_000, Ordering::SeqCst);
        assert_eq!(
            service.due_announcements(61_000),
            vec!["Server restart soon".to_owned()]
        );
        assert!(service.due_announcements(62_000).is_empty());
        let json = service.panel_snapshot_json();
        let value: serde_json::Value = ok(serde_json::from_str(&json));
        assert_eq!(value["plugin"], PLUGIN_NAME);
        assert_eq!(value["announcements"], 1);
        assert_eq!(value["announcements_sent"], 1);
        ok(service.remove_announcement(1));
        assert_eq!(
            service.remove_announcement(1),
            Err(MailError::AnnouncementNotFound)
        );
    }

    #[test]
    fn enable_disable_round_trip() {
        let mut host = LiveServerHost::new();
        let mut manager = PluginManager::new();
        assert!(manager.register(Box::new(SunriseMailPlugin::new())).is_ok());
        assert!(manager.enable_plugin(PLUGIN_NAME, &mut host).is_ok());
        assert_eq!(manager.state(PLUGIN_NAME), Some(&PluginState::Enabled));
        assert!(manager.disable_plugin(PLUGIN_NAME, &mut host).is_ok());
    }
}
