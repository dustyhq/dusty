//! Notifications, expiry and history.

use crate::app::App;
use std::collections::VecDeque;
use std::time::Duration;
use std::time::Instant;

pub(in crate::app) const PROGRESS_NOTICE_DELAY: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum ProgressNotice {
    OpenFile,
    ReloadFile,
    LanguageEdit,
    FormatOnSave,
    Debugger,
    DebugThreads,
    Tutor,
    Registry,
    WorkspaceFolder,
    WorkspaceTrust,
    WorkspaceEdit,
    ExplorerMutation,
    WorkspaceSearch,
    GitAbort,
    Clipboard,
    PluginCommand,
}

/// Owns notification insertion, expiry, history and telemetry writers.
/// The renderer receives a projection, never this owner's mutable state.
pub(super) struct Notifications {
    current: Option<(bool, String)>,
    pending_progress: Vec<(ProgressNotice, Instant, String)>,
    visible_progress: Option<ProgressNotice>,
    /// The current notice is a warning: something degraded, but the work went on.
    warning: bool,
    history: VecDeque<(bool, String)>,
    deadline: Option<Instant>,
    /// File progress is driven by pending reads instead of explicit start and end calls.
    file_progress: Option<ProgressNotice>,
    replacement: Option<std::sync::mpsc::SyncSender<NoticeRequest>>,
    replaced: bool,
}

/// Notifications keep native history even when another surface presents them.
pub(in crate::app) struct NoticeRequest {
    pub message: String,
    pub authority: crate::editor::CommandAuthority,
    pub error: bool,
    pub warning: bool,
}

impl Notifications {
    pub(in crate::app) fn replace(
        &mut self,
        replacement: Option<std::sync::mpsc::SyncSender<NoticeRequest>>,
    ) {
        self.replacement = replacement;
        self.replaced = false;
    }

    fn present(
        &mut self,
        message: &str,
        error: bool,
        warning: bool,
        authority: &crate::editor::CommandAuthority,
    ) {
        self.replaced = self.replacement.as_ref().is_some_and(|replacement| {
            replacement
                .try_send(NoticeRequest {
                    message: message.to_owned(),
                    authority: authority.clone(),
                    error,
                    warning,
                })
                .is_ok()
        });
    }

    pub(in crate::app) fn new() -> Self {
        Self {
            current: None,
            pending_progress: Vec::new(),
            visible_progress: None,
            warning: false,
            history: VecDeque::new(),
            deadline: None,
            file_progress: None,
            replacement: None,
            replaced: false,
        }
    }

    pub(in crate::app) fn record_history(&mut self, message: String, error: bool) {
        if self
            .history
            .back()
            .is_none_or(|(previous_error, previous)| {
                *previous_error != error || previous != &message
            })
        {
            self.history.push_back((error, message));
            if self.history.len() > 200 {
                self.history.pop_front();
            }
        }
    }

    pub(in crate::app) fn notify(
        &mut self,
        message: String,
        error: bool,
        now: Instant,
        timeout: Duration,
        authority: &crate::editor::CommandAuthority,
    ) {
        // Repeated status messages do not perpetually postpone expiry.
        if self
            .current
            .as_ref()
            .is_none_or(|(previous_error, previous)| {
                *previous_error != error || previous != &message
            })
        {
            self.record_history(message.clone(), error);
            self.deadline = (!timeout.is_zero()).then_some(now + timeout);
        }
        self.present(&message, error, false, authority);
        self.visible_progress = None;
        self.current = Some((error, message));
        self.warning = false;
    }

    pub(super) fn warn(
        &mut self,
        message: String,
        now: Instant,
        timeout: Duration,
        authority: &crate::editor::CommandAuthority,
    ) {
        // Record once; warning is part of the replacement's presentation too.
        let replacement = self.replacement.take();
        self.notify(message.clone(), false, now, timeout, authority);
        self.replacement = replacement;
        self.present(&message, false, true, authority);
        self.warning = true;
    }

    pub(super) fn is_warning(&self) -> bool {
        self.current.is_some() && self.warning
    }

    pub(in crate::app) fn clear(&mut self) {
        self.current = None;
        self.deadline = None;
        self.visible_progress = None;
    }

    fn finish_progress(&mut self, kind: ProgressNotice) {
        self.pending_progress
            .retain(|(pending, _, _)| *pending != kind);
        if self.visible_progress == Some(kind) {
            self.clear();
        }
    }

    pub(in crate::app) fn tick(&mut self, now: Instant) -> bool {
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.clear();
            true
        } else {
            false
        }
    }

    pub(in crate::app) fn current(&self) -> Option<(bool, &str)> {
        self.current
            .as_ref()
            .map(|(error, message)| (*error, message.as_str()))
    }

    pub(in crate::app) fn history(&self) -> impl DoubleEndedIterator<Item = &(bool, String)> {
        self.history.iter()
    }
}

/// How long a notice stays on screen.
const NOTICE_TIMEOUT: Duration = Duration::from_secs(4);
const TERMINAL_STARTING_NOTICE: &str = "Starting terminal…";

impl App {
    fn update_file_progress(&mut self) {
        let (opening, reloading) = self.documents.reading();
        let work =
            if opening || self.picker_open.is_some() || self.language.navigation_read_pending(self)
            {
                Some((ProgressNotice::OpenFile, "opening_file"))
            } else if reloading {
                Some((ProgressNotice::ReloadFile, "reloading"))
            } else {
                None
            };
        let kind = work.map(|(kind, _)| kind);
        if self.notices.file_progress != kind {
            if let Some(previous) = self.notices.file_progress {
                self.finish_progress_notice(previous);
            }
            self.notices.file_progress = kind;
            if let Some((kind, key)) = work {
                self.start_progress_notice(kind, self.message(key, &[]));
            }
        }
    }
}

impl App {
    pub(in crate::app) fn notify_message(&mut self, message: String, error: bool) {
        self.tutor.errors += u64::from(error);
        self.notices.notify(
            message,
            error,
            self.clock.monotonic(),
            NOTICE_TIMEOUT,
            &self.effect_authority,
        );
        self.project_notice();
    }
}

impl App {
    /// A small yellow notice: something is missing, but what could be shown is shown.
    pub(in crate::app) fn notify_warning(&mut self, message: String) {
        self.notices.warn(
            message,
            self.clock.monotonic(),
            NOTICE_TIMEOUT,
            &self.effect_authority,
        );
        self.project_notice();
    }
}

impl App {
    pub(in crate::app) fn clear_notice(&mut self) {
        self.notices.clear();
        self.project_notice();
    }
}

impl App {
    pub(in crate::app) fn project_notice(&mut self) {
        let current = if self.notices.replaced {
            None
        } else {
            self.notices.current()
        };
        self.ui.notification = current.map(|(_, message)| message.to_owned()).or_else(|| {
            self.terminal_session
                .starting_notice_due(self.clock.monotonic())
                .then(|| TERMINAL_STARTING_NOTICE.to_owned())
        });
        self.ui.notification_error = current.is_some_and(|(error, _)| error);
        self.ui.notification_warning = self.notices.is_warning();
    }
}

impl App {
    pub(in crate::app) fn start_progress_notice(&mut self, kind: ProgressNotice, message: String) {
        self.finish_progress_notice(kind);
        let due = self.clock.monotonic() + PROGRESS_NOTICE_DELAY;
        self.notices.pending_progress.push((kind, due, message));
    }

    pub(in crate::app) fn finish_progress_notice(&mut self, kind: ProgressNotice) {
        let visible = self.notices.visible_progress == Some(kind);
        self.notices.finish_progress(kind);
        if visible {
            self.project_notice();
        }
    }

    pub(super) fn progress_notice_deadline(&self) -> Option<Instant> {
        if self.notices.current().is_some_and(|(error, _)| error)
            || self.notices.is_warning()
            || self.notices.visible_progress.is_some()
        {
            return None;
        }
        self.notices
            .pending_progress
            .iter()
            .map(|(_, due, _)| *due)
            .min()
    }

    pub(in crate::app) fn update_notification_timer(&mut self) {
        let now = self.clock.monotonic();
        if self.notices.tick(now)
            || (self.notices.current().is_none()
                && self.terminal_session.starting_notice_due(now)
                    != (self.ui.notification.as_deref() == Some(TERMINAL_STARTING_NOTICE)))
        {
            self.project_notice();
        }
        self.update_file_progress();
        // These end when their work does, so a hint can't outlive what it announced.
        for kind in [
            ProgressNotice::WorkspaceFolder,
            ProgressNotice::WorkspaceTrust,
            ProgressNotice::WorkspaceEdit,
            ProgressNotice::ExplorerMutation,
            ProgressNotice::WorkspaceSearch,
        ] {
            let running = match kind {
                ProgressNotice::WorkspaceFolder => self.workspace.root_operation_pending(),
                ProgressNotice::WorkspaceTrust => self.workspace.trust_change_pending(),
                ProgressNotice::WorkspaceEdit => self.workspace_edits.preparing(),
                ProgressNotice::ExplorerMutation => self.explorer.mutation_running(),
                _ => self.search.pending() && !self.search.live(),
            };
            let tracked = self.notices.visible_progress == Some(kind)
                || self
                    .notices
                    .pending_progress
                    .iter()
                    .any(|(pending, _, _)| *pending == kind);
            if tracked && !running {
                self.finish_progress_notice(kind);
            }
        }
        if !self.notices.current().is_some_and(|(error, _)| error)
            && !self.notices.is_warning()
            && self.notices.visible_progress.is_none()
            && let Some(index) = self
                .notices
                .pending_progress
                .iter()
                .position(|(_, due, _)| now >= *due)
        {
            let (kind, _, message) = self.notices.pending_progress.remove(index);
            self.notify_message(message, false);
            self.notices.visible_progress = Some(kind);
        }
    }
}

impl App {
    /// A path as the reader knows it in the project, or whole when it lies outside.
    /// A short name for a notification: outside the workspace a full path would fill the toast.
    pub(in crate::app) fn notice_file_label(&self, path: &std::path::Path) -> String {
        let label = self.workspace_relative_label(path);
        if std::path::Path::new(&label).is_absolute() {
            path.file_name()
                .map_or(label, |name| name.to_string_lossy().into_owned())
        } else {
            label
        }
    }
}

impl App {
    pub(in crate::app) fn show_error(&mut self, error: impl std::fmt::Display) {
        self.notify_message(error.to_string(), true);
    }
}
use crate::app::commands::AppEffect;

use crate::app::picker::PickerPayload;
use crate::workspace::PickerAction;
use crate::workspace::PickerItem;
use crate::workspace::PickerItemId;

impl App {
    pub(in crate::app) fn process_notifications_effect(
        &mut self,
        effect: AppEffect,
    ) -> Result<(), AppEffect> {
        match effect {
            AppEffect::NotificationHistory => {
                let items = self
                    .notices
                    .history()
                    .rev()
                    .enumerate()
                    .map(|(index, (error, message))| {
                        (
                            PickerItem {
                                badge: String::new(),
                                kind: crate::workspace::PickerItemKind::Entry,
                                id: PickerItemId(format!("notification:{index}")),
                                label: message.clone(),
                                detail: if *error {
                                    "error".into()
                                } else {
                                    "info".into()
                                },
                                source: "application".into(),
                                action: PickerAction::None,
                            },
                            PickerPayload::Notice {
                                title: "Notification".into(),
                                text: message.clone(),
                            },
                        )
                    })
                    .collect();
                self.clear_notice();
                self.install_picker("Notifications".into(), items);
            }
            AppEffect::NotificationDismiss => {
                self.clear_notice();
            }
            effect => return Err(effect),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::app::notifications::Notifications;
    use crate::editor::CommandAuthority::Host;
    use std::time::Duration;
    use std::time::Instant;

    #[test]
    fn replacement_receives_native_notices_and_preserves_history_with_fallback() {
        let now = Instant::now();
        let mut notices = Notifications::new();
        let (sender, receiver) = std::sync::mpsc::sync_channel(2);
        notices.replace(Some(sender));
        notices.notify("saved".into(), false, now, Duration::ZERO, &Host);
        let request = receiver.try_recv().unwrap();
        assert_eq!(request.message, "saved");
        assert!(!request.error);
        assert!(!request.warning);
        assert!(notices.replaced);
        notices.warn("offline".into(), now, Duration::ZERO, &Host);
        let warning = receiver.try_recv().unwrap();
        assert!(warning.warning);
        assert_eq!(notices.history().count(), 2);
        drop(receiver);
        notices.notify("error".into(), true, now, Duration::ZERO, &Host);
        assert!(!notices.replaced);
        assert_eq!(notices.current(), Some((true, "error")));
        assert_eq!(notices.history().count(), 3);
    }

    #[test]
    fn explicit_insertion_owns_history_and_expiry_without_observing_ui() {
        let now = Instant::now();
        let mut notices = Notifications::new();
        notices.notify("first".into(), false, now, Duration::from_secs(1), &Host);
        notices.notify(
            "first".into(),
            false,
            now + Duration::from_millis(900),
            Duration::from_secs(1),
            &Host,
        );
        assert_eq!(notices.history().count(), 1);
        assert!(!notices.tick(now + Duration::from_millis(999)));
        assert!(notices.tick(now + Duration::from_secs(1)));
        assert_eq!(notices.current(), None);
        assert_eq!(notices.history().count(), 1);
        notices.notify("error".into(), true, now, Duration::ZERO, &Host);
        assert!(!notices.tick(now + Duration::from_secs(60)));
        assert_eq!(notices.current(), Some((true, "error")));
        notices.clear();
        assert_eq!(notices.current(), None);
        notices.warn("offline".into(), now, Duration::ZERO, &Host);
        assert!(notices.is_warning());
        notices.notify("back".into(), false, now, Duration::ZERO, &Host);
        assert!(!notices.is_warning());
    }

    #[test]
    fn changed_severity_records_a_new_notice_and_restarts_expiry() {
        let now = Instant::now();
        let mut notices = Notifications::new();
        notices.notify("offline".into(), false, now, Duration::from_secs(1), &Host);
        notices.notify(
            "offline".into(),
            true,
            now + Duration::from_millis(900),
            Duration::from_secs(1),
            &Host,
        );
        assert_eq!(notices.current(), Some((true, "offline")));
        assert_eq!(
            notices.history().cloned().collect::<Vec<_>>(),
            vec![(false, "offline".into()), (true, "offline".into()),]
        );
        assert!(!notices.tick(now + Duration::from_secs(1)));
        assert!(notices.tick(now + Duration::from_millis(1900)));
    }

    #[test]
    fn history_retains_only_the_latest_two_hundred_notices() {
        let now = Instant::now();
        let mut notices = Notifications::new();
        for index in 0..205 {
            notices.notify(index.to_string(), false, now, Duration::ZERO, &Host);
        }
        assert_eq!(notices.history().count(), 200);
        assert_eq!(notices.history().next().unwrap().1, "5");
        assert_eq!(notices.history().next_back().unwrap().1, "204");
    }
}
