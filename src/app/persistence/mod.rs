//! Persistence I/O, history, session capture and pending restores.
//! Dispatch composes other owners' snapshots and consumes checked editor/window plans.
use crate::persistence::HISTORY_LIMIT;
use crate::persistence::HistoryWrite;
use crate::persistence::PersistedState;
use crate::persistence::PersistenceError;
use crate::persistence::PersistenceEvent;
use crate::persistence::PersistenceId;
use crate::persistence::PersistencePolicy;
use crate::persistence::PersistenceWorker;
use crate::persistence::SessionWrite;
use std::path::PathBuf;

pub(in crate::app) const RECENT_FILE_LIMIT: usize = 256;
pub(in crate::app) const MARK_LIMIT: usize = 256;
pub(in crate::app) const JUMP_LIMIT: usize = 1024;
pub(in crate::app) const CHANGE_LIMIT: usize = 1024;
pub(in crate::app) const STATE_ENTRY_LIMIT: usize = 10_000;
pub(in crate::app) const STATE_MAXIMUM_BYTES: usize = 4 * 1024 * 1024;
pub(in crate::app) const STATE_FILE: &str = "session.json";
pub(in crate::app) const PERSISTENCE_QUEUE_CAPACITY: usize = 4;

mod session;
pub(in crate::app) use session::RestoreContext;
pub(in crate::app) use session::RestorePrepared;
pub(in crate::app) use session::RestoreReady;
pub(in crate::app) use session::RestoreUpdate;
#[cfg(test)]
#[cfg(test)]
pub(in crate::app) use session::capture_persisted_layout;

#[derive(Default)]
struct HistoryEdits {
    commands: Vec<String>,
    searches: Vec<String>,
}
impl HistoryEdits {
    fn trim(history: &mut Vec<String>) {
        let excess = history.len().saturating_sub(HISTORY_LIMIT);
        history.drain(..excess);
    }

    fn prepend(&mut self, mut earlier: Self) {
        earlier.commands.append(&mut self.commands);
        earlier.searches.append(&mut self.searches);
        Self::trim(&mut earlier.commands);
        Self::trim(&mut earlier.searches);
        *self = earlier;
    }
}

#[derive(Clone, Copy)]
enum AuxiliaryWrite {
    ClearHistory,
    CheckpointLayout,
}

pub(in crate::app) struct Persistence {
    load_source: Option<session::RestoreSource>,
    restore: Option<session::PendingRestore>,
    initial_scratch: Option<crate::editor::BufferId>,
    initial_layout_revision: Option<u64>,
    home_pin_revision: u64,
    home_layout_rebased: bool,
    ignored_read: Option<PersistenceId>,
    history: HistoryEdits,
    saving_history: HistoryEdits,
    restored_layout: bool,
    recent_files: Vec<crate::persistence::RecentFile>,
    marks: Vec<crate::persistence::PersistedMark>,
    mark_sources: std::collections::HashMap<
        String,
        (
            crate::editor::BufferId,
            crate::editor::text::TextVersion,
            crate::editor::text::BufferRevision,
        ),
    >,
    jumps: Vec<crate::persistence::PersistedLocation>,
    /// Where `ctrl-o`/`ctrl-i` stand in `jumps`; `None` is past the newest entry.
    jump_index: Option<usize>,
    changes: Vec<crate::persistence::PersistedLocation>,
    worker: PersistenceWorker,
    path: PathBuf,
    pending: Option<(PersistenceId, bool)>,
    save_requested: bool,
    explicit_save_requested: bool,
    saving_explicit_layout: bool,
    saved_notice: bool,
    auxiliary: std::collections::HashMap<PersistenceId, AuxiliaryWrite>,
    history_clear_notice: Option<bool>,
    failure: Option<String>,
    undo_saves: Vec<(PathBuf, std::sync::mpsc::Receiver<Result<(), String>>)>,
    undo_failures: std::collections::BTreeMap<PathBuf, String>,
    closing: bool,
    save_expected: bool,
    saved_on_exit: bool,
    exit_request: Option<PersistenceId>,
    navigation_reads: std::collections::HashMap<
        crate::files::RequestId,
        Option<crate::persistence::PersistedLocation>,
    >,
    /// Until when the first frame waits for the last session to come back, so starting Dusty
    /// never shows the dashboard for a moment before the saved files replace it.
    startup_wait: Option<std::time::Instant>,
}
/// How long the first frame waits for the last session before drawing what is there.
const STARTUP_RESTORE_WAIT: std::time::Duration = std::time::Duration::from_millis(300);

impl Persistence {
    /// Whether the first frame should still wait for the last session to come back.
    pub(in crate::app) fn hold_for_startup_restore(&mut self, now: std::time::Instant) -> bool {
        let waiting = self
            .startup_wait
            .is_some_and(|until| now < until && (self.loading() || self.restoring()));
        if !waiting {
            self.startup_wait = None;
        }
        waiting
    }
    pub(in crate::app) fn loading(&self) -> bool {
        self.pending.is_some_and(|(_, saving)| !saving)
    }

    pub(in crate::app) fn stop_startup_wait(&mut self) {
        self.startup_wait = None;
    }
    pub(in crate::app) fn run_tutor(
        &self,
        run: impl FnOnce() + Send + 'static,
    ) -> Result<(), crate::persistence::PersistenceError> {
        self.worker.run_tutor(run)
    }
    pub(in crate::app) fn undo_directory(&self) -> PathBuf {
        self.path.parent().expect("state directory").join("undo")
    }
    pub(in crate::app) fn new(worker: PersistenceWorker, path: PathBuf) -> Self {
        Self {
            load_source: None,
            restore: None,
            initial_scratch: None,
            initial_layout_revision: None,
            home_pin_revision: 0,
            home_layout_rebased: false,
            ignored_read: None,
            history: HistoryEdits::default(),
            saving_history: HistoryEdits::default(),
            restored_layout: false,
            recent_files: Vec::new(),
            marks: Vec::new(),
            mark_sources: Default::default(),
            jumps: Vec::new(),
            jump_index: None,
            changes: Vec::new(),
            worker,
            path,
            pending: None,
            save_requested: false,
            explicit_save_requested: false,
            saving_explicit_layout: false,
            saved_notice: false,
            auxiliary: Default::default(),
            history_clear_notice: None,
            failure: None,
            undo_saves: Vec::new(),
            undo_failures: Default::default(),
            closing: false,
            save_expected: false,
            saved_on_exit: false,
            exit_request: None,
            navigation_reads: Default::default(),
            startup_wait: None,
        }
    }
    pub(in crate::app) fn remember_initial_layout(&mut self, state: &crate::editor::EditorState) {
        self.initial_scratch = state.active_buffer_id();
        self.initial_layout_revision = state.layout_revision();
    }
    pub(in crate::app) fn rebase_home_layout(
        &mut self,
        state: &crate::editor::EditorState,
        pin_revision: u64,
    ) {
        self.remember_initial_layout(state);
        self.home_pin_revision = pin_revision;
        self.restored_layout = false;
        self.home_layout_rebased = true;
    }
    fn layout_revisions_changed(
        &self,
        state: &crate::editor::EditorState,
        pin_revision: u64,
    ) -> bool {
        state.layout_revision().is_none()
            || self.initial_layout_revision != state.layout_revision()
            || self.home_pin_revision != pin_revision
    }
    fn layout_has_changed(&self, state: &crate::editor::EditorState, pin_revision: u64) -> bool {
        // Track editor topology even when the last pane is closed. Native surfaces and
        // dirty indicators don't count; user pin changes have their own revision.
        self.layout_revisions_changed(state, pin_revision)
            || !self.home_layout_rebased && !self.layout_is_initial(state)
    }
    /// Native startup surfaces and work on a pathless scratch are not layout changes.
    fn layout_is_initial(&self, state: &crate::editor::EditorState) -> bool {
        let mut windows = state.editor_windows();
        match (windows.next(), self.initial_scratch) {
            (None, None) => true,
            (Some(window), Some(scratch)) if windows.next().is_none() => {
                state
                    .window_view(window.id)
                    .and_then(|view| state.views.get(view))
                    .is_some_and(|view| view.buffer == scratch)
                    && state
                        .buffers
                        .get(scratch)
                        .is_some_and(|buffer| buffer.path.is_none())
            }
            _ => false,
        }
    }
    pub(in crate::app) fn track_undo_save(
        &mut self,
        path: PathBuf,
        reply: std::sync::mpsc::Receiver<Result<(), String>>,
    ) {
        self.undo_saves.push((path, reply));
    }
    pub(in crate::app) fn undo_pending(&self) -> bool {
        !self.undo_saves.is_empty()
    }
    pub(in crate::app) fn poll_undo_saves(&mut self) -> Vec<String> {
        let mut errors = Vec::new();
        self.undo_saves.retain(|(path, reply)| {
            let error = match reply.try_recv() {
                Ok(Ok(())) => {
                    self.undo_failures.remove(path);
                    return false;
                }
                Ok(Err(error)) => error,
                Err(std::sync::mpsc::TryRecvError::Empty) => return true,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    "undo history worker stopped".into()
                }
            };
            let message = format!("could not save undo history: {error}");
            self.undo_failures.insert(path.clone(), message.clone());
            errors.push(message);
            false
        });
        errors
    }
    pub(in crate::app) fn undo_shutdown_result(&self) -> Result<(), String> {
        if self.undo_pending() {
            return Err("undo history writes did not finish before the exit deadline".into());
        }
        self.undo_failures
            .values()
            .next()
            .cloned()
            .map_or(Ok(()), Err)
    }
    pub(in crate::app) fn register_navigation_read(
        &mut self,
        id: crate::files::RequestId,
        location: Option<crate::persistence::PersistedLocation>,
    ) {
        self.navigation_reads.insert(id, location);
    }
    pub(in crate::app) fn take_navigation_read(
        &mut self,
        id: crate::files::RequestId,
    ) -> Option<Option<crate::persistence::PersistedLocation>> {
        self.navigation_reads.remove(&id)
    }
    pub(in crate::app) fn forget_document_request(&mut self, id: crate::files::RequestId) {
        self.navigation_reads.remove(&id);
    }
    pub(in crate::app) fn record_history(&mut self, kind: PromptKind, input: &str) {
        let history = if kind == PromptKind::Command {
            &mut self.history.commands
        } else {
            &mut self.history.searches
        };
        history.push(input.into());
        HistoryEdits::trim(history);
    }
    fn clear_history(&mut self, policy: PersistencePolicy) -> Result<(), PersistenceError> {
        let id = self.worker.clear_history(self.path.clone(), policy)?;
        self.auxiliary.insert(id, AuxiliaryWrite::ClearHistory);
        // Earlier submissions are ordered before the clear, even if they have not replied.
        self.history = HistoryEdits::default();
        self.saving_history = HistoryEdits::default();
        Ok(())
    }

    fn checkpoint_layout(
        &mut self,
        layout: Option<PersistedSession>,
        policy: PersistencePolicy,
    ) -> Result<(), PersistenceError> {
        let id = self
            .worker
            .checkpoint_layout(self.path.clone(), policy, layout)?;
        self.auxiliary.insert(id, AuxiliaryWrite::CheckpointLayout);
        Ok(())
    }
    pub(in crate::app) fn request_explicit_save(&mut self) {
        self.explicit_save_requested = true;
    }
    fn take_saved_notice(&mut self) -> bool {
        std::mem::take(&mut self.saved_notice)
    }
    pub(in crate::app) fn request_save(&mut self) {
        if !self.closing {
            self.save_requested = true;
        }
    }
    pub(in crate::app) fn take_save_request(&mut self) -> bool {
        !self.pending() && !self.closing && std::mem::take(&mut self.save_requested)
    }
    pub(in crate::app) fn pending(&self) -> bool {
        self.pending.is_some() || !self.auxiliary.is_empty()
    }
    pub(in crate::app) fn load(&mut self, policy: PersistencePolicy) -> Result<(), String> {
        if self.pending() || self.closing {
            return Err("The session file is busy. Try again in a moment.".into());
        }
        let id = self
            .worker
            .read(self.path.clone(), policy)
            .map_err(|e| self.failed(e))?;
        self.pending = Some((id, false));
        self.failure = None;
        Ok(())
    }
    fn save(
        &mut self,
        mut state: PersistedState,
        policy: PersistencePolicy,
        session_write: SessionWrite,
        explicit: bool,
    ) -> Result<(), String> {
        if self.pending() {
            return Err("The session is still being saved.".into());
        }
        self.save_requested = false;
        state.command_history.clone_from(&self.history.commands);
        state.search_history.clone_from(&self.history.searches);
        let id = self
            .worker
            .write_with_session_policy(
                self.path.clone(),
                state,
                policy,
                session_write,
                self.ignored_read,
                HistoryWrite::Append,
            )
            .map_err(|e| self.failed(e))?;
        self.saving_history = std::mem::take(&mut self.history);
        self.saving_explicit_layout = explicit && session_write == SessionWrite::Replace;
        self.pending = Some((id, true));
        if self.closing {
            self.exit_request = Some(id);
            self.saved_on_exit = false;
        }
        self.failure = None;
        Ok(())
    }
    pub(in crate::app) fn failed(&mut self, error: impl std::fmt::Display) -> String {
        let message = error.to_string().chars().take(1024).collect::<String>();
        self.failure = Some(message.clone());
        message
    }
    pub(in crate::app) fn poll(
        &mut self,
        health: &mut crate::app::health::Health,
    ) -> Option<Result<Box<PersistedState>, String>> {
        loop {
            let event = match self.worker.try_event() {
                Ok(Some(event)) => event,
                Ok(None) => return None,
                Err(error) => {
                    if !self.pending() {
                        return None;
                    }
                    self.pending = None;
                    if self
                        .auxiliary
                        .values()
                        .any(|operation| matches!(operation, AuxiliaryWrite::ClearHistory))
                    {
                        self.history_clear_notice = Some(false);
                    }
                    self.auxiliary.clear();
                    self.history
                        .prepend(std::mem::take(&mut self.saving_history));
                    return Some(Err(self.failed(error)));
                }
            };
            let request_id = match &event {
                PersistenceEvent::Loaded { request_id, .. }
                | PersistenceEvent::Saved { request_id }
                | PersistenceEvent::Edited { request_id }
                | PersistenceEvent::Failed { request_id, .. } => *request_id,
            };
            if let Some(operation) = self.auxiliary.remove(&request_id) {
                let success = matches!(&event, PersistenceEvent::Edited { .. });
                match operation {
                    AuxiliaryWrite::ClearHistory => self.history_clear_notice = Some(success),
                    AuxiliaryWrite::CheckpointLayout if !success => {
                        return Some(Err(self.failed("Couldn't save the layout")));
                    }
                    AuxiliaryWrite::CheckpointLayout => {}
                }
                continue;
            }
            let Some((expected, saving)) = self.pending else {
                continue;
            };
            if expected != request_id {
                continue;
            }
            self.pending = None;
            match event {
                PersistenceEvent::Loaded { state, .. } if !saving && !self.closing => {
                    return Some(Ok(state));
                }
                PersistenceEvent::Loaded { .. } if !saving => {
                    self.ignored_read = Some(request_id);
                }
                PersistenceEvent::Saved { .. } if saving => {
                    self.saving_history = HistoryEdits::default();
                    self.saved_on_exit = self.exit_request == Some(request_id);
                    if self.saving_explicit_layout && !self.explicit_save_requested {
                        self.saved_notice = true;
                    }
                }
                PersistenceEvent::Failed {
                    error: PersistenceError::Io(error),
                    ..
                } if !saving && error.kind() == std::io::ErrorKind::NotFound => {}
                event => {
                    self.history
                        .prepend(std::mem::take(&mut self.saving_history));
                    return Some(Err(match event {
                        PersistenceEvent::Failed { error, .. } if !saving => {
                            health.record(
                                crate::telemetry::LogLevel::Error,
                                "session",
                                "read-failed",
                                std::collections::BTreeMap::from([(
                                    "error".into(),
                                    format!("{error:?}"),
                                )]),
                            );
                            self.failed(match error {
                                PersistenceError::Io(_) => "Couldn't read the saved session. Check that Dusty can access the state folder.",
                                PersistenceError::Json(_) => "Couldn't read the saved session. The file is damaged.",
                                PersistenceError::UnsupportedVersion(_) => "This version of Dusty can't open the saved session.",
                                _ => "Couldn't open the saved session. Open your files to start a new one.",
                            })
                        }
                        PersistenceEvent::Failed { error, .. } => self.failed(error),
                        _ => self.failed("the session file gave an unexpected answer"),
                    }));
                }
            }
        }
    }
    pub(in crate::app) fn begin_shutdown(&mut self, save_expected: bool) {
        self.closing = true;
        self.save_expected = save_expected;
        self.saved_on_exit = false;
        self.exit_request = None;
    }
    pub(in crate::app) fn shutdown_result(&self) -> Result<(), String> {
        if self.pending() {
            return Err(
                "The session didn't finish saving before Dusty quit; it may still finish.".into(),
            );
        }
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        if self.save_expected && !self.saved_on_exit {
            return Err("The session wasn't saved on quit; the last saved one is kept.".into());
        }
        Ok(())
    }
}

pub(in crate::app) mod restore;

pub(in crate::app) mod commands;

use crate::app::App;
use crate::app::documents::mode_name_large;
use crate::app::windows::NativeDescriptions;
use crate::app::windows::RestoreWindowPolicy;
use crate::app::windows::WindowCandidate;
use crate::persistence::PersistedLargeFileOverride;
use crate::persistence::PersistedSession;
use crate::persistence::PersistedWindowRule;
use crate::persistence::STATE_VERSION;
use crate::process::PtyId;
use crate::ui::PromptKind;
use crate::ui::render::SCRATCH_LABEL;

impl App {
    fn persistence_policy(&self) -> PersistencePolicy {
        PersistencePolicy {
            maximum_file_bytes: STATE_MAXIMUM_BYTES,
            maximum_entries: STATE_ENTRY_LIMIT,
        }
    }
}

impl App {
    /// Asked for by the user, a saved session replaces what is open unless that would lose work.
    pub(in crate::app) fn load_session_on_request(&mut self) {
        if !self.configuration.settings().persistence.enabled {
            self.show_error(self.message("session_disabled", &[]));
            return;
        }
        if self.state.buffers.values().any(|buffer| buffer.dirty) {
            self.show_error(self.message("session_load_dirty", &[]));
            return;
        }
        let result = self.persistence.load_session(
            self.persistence_policy(),
            RestoreContext {
                editor: &self.state,
                workspace: &self.workspace,
                input: &self.input,
                windows: &self.window_session,
                configuration: self.configuration.binding_revision(),
            },
            Some(session::RestoreKind::Requested),
        );
        match result {
            Ok(()) => {
                self.session_load_requested = true;
                self.tooling.begin_restore();
                self.debugger_session.begin_restore();
                self.configuration.begin_theme_restore();
            }
            Err(error) => self.show_error(error),
        }
    }
}

impl App {
    pub(in crate::app) fn load_persistence(&mut self) {
        let configured = &self.configuration.settings().persistence;
        if !configured.enabled || !configured.restore_on_startup || self.workspace.safe_mode() {
            return;
        }
        let startup =
            !self.documents.has_startup_work() && self.persistence.layout_is_initial(&self.state);
        if let Err(error) = self.persistence.load_session(
            self.persistence_policy(),
            RestoreContext {
                editor: &self.state,
                workspace: &self.workspace,
                input: &self.input,
                windows: &self.window_session,
                configuration: self.configuration.binding_revision(),
            },
            startup.then_some(session::RestoreKind::Startup),
        ) {
            self.ui.config_diagnostic = Some(error);
        } else {
            self.persistence.startup_wait = Some(self.clock.monotonic() + STARTUP_RESTORE_WAIT);
            self.tooling.begin_restore();
            self.debugger_session.begin_restore();
            self.configuration.begin_theme_restore();
        }
    }
}

impl App {
    pub(in crate::app) fn capture_window_rules(&self) -> Vec<PersistedWindowRule> {
        // An agent can take terminal selection without becoming the regular terminal panel.
        // If it covered a shell, persist that shell's request rather than the agent's dock.
        let terminal = self
            .window_session
            .native_ids()
            .covered_shell_id()
            .map(PtyId)
            .into_iter()
            .chain(self.terminal_session.selected())
            .chain(self.terminal_session.panel())
            .find(|&id| self.terminal_session.contains(id) && !self.agent_terminal(id));
        self.window_session.persisted_rules(terminal.map(|id| id.0))
    }
}

impl App {
    pub(in crate::app) fn prepare_configured_window_rules(
        &self,
        windows: &crate::config::WindowsConfig,
    ) -> Result<WindowCandidate, String> {
        let terminals = self.terminal_session.descriptions();
        self.window_session.prepare_rules(
            windows,
            NativeDescriptions {
                signature: self.native_surface_signature(),
                explorer_title: &self.message("explorer_title", &[]),
                dashboard_title: &self.configuration.dashboard().identity,
                picker_title: self
                    .ui
                    .picker
                    .as_ref()
                    .map_or("Picker", |picker| &picker.title),
                terminals: &terminals,
            },
        )
    }
}

impl App {
    pub(in crate::app) fn apply_persisted_window_rules(
        &mut self,
        rules: &[PersistedWindowRule],
    ) -> Result<(), String> {
        let terminals = self.terminal_session.descriptions();
        let candidate = self.window_session.prepare_persisted_rules(
            rules,
            NativeDescriptions {
                signature: self.native_surface_signature(),
                explorer_title: &self.message("explorer_title", &[]),
                dashboard_title: &self.configuration.dashboard().identity,
                picker_title: self
                    .ui
                    .picker
                    .as_ref()
                    .map_or("Picker", |picker| &picker.title),
                terminals: &terminals,
            },
        )?;
        self.window_session.accept_current(
            candidate,
            &self.state.window_version(),
            &mut self.state,
        )?;
        let requires_projection = self.window_session.graph().active_tab().is_some();
        self.reconcile_editor_windows();
        if requires_projection && self.compositor_projection().is_none() {
            return Err("persisted window projection could not be published".into());
        }
        Ok(())
    }
}

impl App {
    #[cfg(test)]
    pub(in crate::app) fn capture_session(&self) -> Option<PersistedSession> {
        self.try_capture_session().ok().flatten()
    }
}

impl App {
    fn capture_wrap_byte(
        &self,
        tab: crate::windows::WorkspaceTabId,
        id: crate::editor::ViewId,
    ) -> Option<usize> {
        let view = &self.state.views[id];
        if view.scroll_wrap_row == 0 {
            return None;
        }
        let width = crate::ui::view_pane_viewport(&self.state, &self.ui, id)
            .map(|pane| pane.width)
            .or_else(|| {
                // A tab that is not on screen still uses the same workspace width.
                let bounds = self.compositor_projection()?.tiled_bounds;
                let window = self.state.view_window(id)?;
                crate::windows::TiledLayoutSnapshot {
                    root: self.state.tab_layout(tab)?,
                    focused: self.state.tab_focused_window(tab),
                }
                .project(
                    bounds,
                    crate::windows::PANE_MINIMUM_WIDTH,
                    crate::windows::PANE_MINIMUM_HEIGHT,
                )
                .windows
                .into_iter()
                .find(|pane| pane.window == window)
                .map(|pane| pane.rect.width)
            })?;
        let rows = self.restore_visual_rows(id, width);
        let top = crate::ui::render::VisualRowAnchor {
            line: view.scroll_line,
            wrap_row: view.scroll_wrap_row,
        };
        let line = self.state.buffers[view.buffer]
            .text
            .line_to_byte(top.line)
            .ok()?;
        Some(line.get() + rows.row_slice(rows.normalize(top)).byte_start)
    }

    fn restore_visual_rows(
        &self,
        id: crate::editor::ViewId,
        width: u16,
    ) -> crate::ui::render::VisualRowModel<'_> {
        let view = &self.state.views[id];
        let text = &self.state.buffers[view.buffer].text;
        let config = self.configuration.settings();
        let wrap = config.editor.wrap
            && !self.ui.large_file_buffers.contains(&view.buffer)
            && crate::ui::render::editor_state_content_width(
                &self.state,
                text,
                &config.editor,
                width,
            ) > 0;
        crate::ui::render::VisualRowModel::new_for_state(
            &self.state,
            text,
            id,
            &self.ui,
            config,
            width,
            wrap,
        )
    }

    /// Resolve restored screen positions once their own panes have actual widths.
    pub(in crate::app) fn restore_wrap_positions(&mut self) {
        if !self
            .state
            .views
            .values()
            .any(|view| view.restored_wrap_byte.is_some())
        {
            return;
        }
        let anchors = self
            .state
            .views
            .iter()
            .filter_map(|(id, view)| {
                let byte = view.restored_wrap_byte?;
                let viewport = crate::ui::view_pane_viewport(&self.state, &self.ui, id)?;
                let anchor = self
                    .restore_visual_rows(id, viewport.width)
                    .cursor_anchor(byte);
                Some((id, anchor))
            })
            .collect::<Vec<_>>();
        for (id, anchor) in anchors {
            let view = &mut self.state.views[id];
            view.scroll_line = anchor.line;
            view.scroll_wrap_row = anchor.wrap_row;
            view.restored_wrap_byte = None;
        }
    }

    pub(in crate::app) fn try_capture_session(&self) -> Result<Option<PersistedSession>, String> {
        self.persistence.capture_session(
            &self.state,
            &self.workspace,
            &self.window_session,
            self.capture_window_rules(),
            &self.extension.virtual_descriptor_sources(),
            |tab, view| self.capture_wrap_byte(tab, view),
        )
    }
}

impl App {
    pub(in crate::app) fn rebase_home_layout(&mut self) {
        self.persistence
            .rebase_home_layout(&self.state, self.window_session.pin_revision());
    }

    pub(in crate::app) fn layout_has_changed(&self) -> bool {
        self.persistence
            .layout_has_changed(&self.state, self.window_session.pin_revision())
    }

    pub(in crate::app) fn replaces_saved_layout_on_automatic_save(&self) -> bool {
        if self.tutor.owns_layout(&self.state.workspace_root)
            || self.tutor.returning_home()
                && (self.persistence.restoring()
                    || !self
                        .persistence
                        .layout_revisions_changed(&self.state, self.window_session.pin_revision()))
        {
            return false;
        }
        self.persistence.restored_layout || self.layout_has_changed()
    }

    pub(in crate::app) fn clear_persisted_history(&mut self) {
        if !self.configuration.settings().persistence.enabled || self.workspace.safe_mode() {
            self.input.clear_history();
            self.persistence.history = HistoryEdits::default();
            self.notify_message("History cleared for this run.".into(), false);
        } else if self
            .persistence
            .clear_history(self.persistence_policy())
            .is_ok()
        {
            self.input.clear_history();
        } else {
            self.show_error("Couldn't clear command and search histories");
        }
    }

    /// Saves the layout of the `home` folder while the workspace has already moved elsewhere,
    /// such as into a tutor practice project.
    pub(in crate::app) fn checkpoint_home_layout(
        &mut self,
        layout: Option<PersistedSession>,
        home: PathBuf,
    ) {
        if !self.configuration.settings().persistence.enabled || self.workspace.safe_mode() {
            return;
        }
        self.persistence.set_home_folder(home);
        if self
            .persistence
            .checkpoint_layout(layout, self.persistence_policy())
            .is_err()
        {
            self.show_error("Couldn't save the layout");
        }
    }

    pub(in crate::app) fn save_persistence(&mut self) {
        if !self.configuration.settings().persistence.enabled || self.workspace.safe_mode() {
            return;
        }
        self.persistence.reconcile_marks(&self.state);
        if self.persistence.pending() {
            self.persistence.request_save();
            return;
        }
        let explicit = std::mem::take(&mut self.persistence.explicit_save_requested);
        let mut metadata = self.tooling.metadata();
        match self.configuration.theme_state() {
            Ok(Some(theme)) => {
                metadata.insert("ui.theme.snapshot".into(), theme);
            }
            Ok(None) => {}
            Err(error) => {
                self.ui.config_diagnostic = Some(error);
                return;
            }
        }
        let layout = (explicit || self.replaces_saved_layout_on_automatic_save())
            .then(|| self.try_capture_session());
        let (session, session_write) = match layout {
            None => (None, SessionWrite::Keep),
            Some(Ok(session)) => (session, SessionWrite::Replace),
            Some(Err(error)) => {
                self.ui.config_diagnostic = Some(error);
                return;
            }
        };
        self.debugger_session
            .sync_breakpoint_locations(&mut self.state);
        let state = PersistedState {
            version: STATE_VERSION,
            session,
            other_sessions: Vec::new(),
            // Older sessions saved tutor files as recent; saving again drops them.
            recent_files: self
                .persistence
                .recent_files()
                .iter()
                .filter(|file| !crate::app::tutor::in_practice_project(&file.path))
                .cloned()
                .collect(),
            marks: self.persistence.marks().to_vec(),
            // The tutor's lessons walk jumps and changes in its practice project, which is
            // deleted when the tutor ends, so they are kept only until then.
            jumps: outside_practice_projects(self.persistence.jumps()),
            changes: outside_practice_projects(self.persistence.changes()),
            command_history: Vec::new(),
            search_history: Vec::new(),
            breakpoints: self.debugger_session.persisted_breakpoints(&self.state),
            large_file_overrides: self
                .documents
                .policy_overrides()
                .filter_map(|(id, mode)| {
                    let path = self.state.buffers.get(id)?.path.clone()?;
                    Some(PersistedLargeFileOverride {
                        path,
                        mode: mode_name_large(mode).into(),
                    })
                })
                .take(STATE_ENTRY_LIMIT)
                .collect(),
            watches: self.debugger_session.persisted_watches(),
            metadata,
        };
        self.persistence.set_folder(&self.workspace);
        if let Err(error) =
            self.persistence
                .save(state, self.persistence_policy(), session_write, explicit)
        {
            self.ui.config_diagnostic = Some(error);
        }
    }
}

impl App {
    pub(in crate::app) fn process_persistence_events(&mut self) {
        for error in self.persistence.poll_undo_saves() {
            self.show_error(error);
        }
        self.read_persistence_events();
        if !self.persistence.pending() {
            self.tooling.finish_restore();
            self.debugger_session.finish_restore();
        }
        // A project with no saved session file finishes loading without any event.
        if self.session_load_requested && !self.persistence.pending() {
            self.session_load_requested = false;
            self.notify_message(self.message("session_load_none", &[]), false);
        }
    }
}

impl App {
    fn read_persistence_events(&mut self) {
        while let Some(event) = self.persistence.poll(&mut self.health) {
            match event {
                Ok(mut state) => {
                    let session = state.session.clone();
                    self.tooling.restore(&state.metadata);
                    let snapshot = state.metadata.get("ui.theme.snapshot").map(String::as_str);
                    let theme = if self.session_load_requested {
                        self.configuration.restore_theme(snapshot)
                    } else {
                        // The state came from the persistence worker; decode the bounded
                        // snapshot here so the first draw doesn't wait for another worker.
                        self.configuration.restore_startup_theme(snapshot)
                    };
                    if let Err(error) = theme {
                        self.ui.config_diagnostic = Some(error);
                    }
                    if let Some(session) = &session {
                        self.report_unavailable_persisted_content(session);
                    }
                    self.persistence.restore_history(&mut state);
                    self.debugger_session.restore(
                        state.breakpoints,
                        state.watches,
                        &self.workspace,
                        &mut self.state,
                    );
                    self.documents.restore_policy(
                        state
                            .large_file_overrides
                            .into_iter()
                            .map(|entry| (entry.path, entry.mode)),
                    );
                    self.input.restore_history(
                        state.command_history,
                        state.search_history,
                        &self.persistence.history.commands,
                        &self.persistence.history.searches,
                    );
                    let requested = std::mem::take(&mut self.session_load_requested);
                    if let Some(session) = session {
                        self.session_restore_notice = requested;
                        self.restore_session(session);
                    } else if requested {
                        self.notify_message(self.message("session_load_none", &[]), false);
                    }
                }
                Err(error) => {
                    self.session_load_requested = false;
                    self.ui.config_diagnostic = Some(error);
                }
            }
        }
        if self.persistence.take_save_request() {
            self.save_persistence();
        }
        if self.persistence.take_saved_notice() {
            self.notify_message(self.message("session_saved", &[]), false);
        }
        match self.persistence.history_clear_notice.take() {
            Some(true) => self.notify_message(self.message("history_cleared", &[]), false),
            Some(false) => self.show_error("Couldn't clear command and search histories"),
            None => {}
        }
    }
}

impl App {
    pub(in crate::app) fn report_unavailable_persisted_content(
        &mut self,
        session: &PersistedSession,
    ) {
        // ponytail: production 0.2 has no source-owned restore callback; report
        // unavailable descriptors rather than inventing host-side provider authority.
        let unavailable = session.unavailable_virtual_descriptors();
        if !unavailable.is_empty() {
            let only_health = unavailable.len() == 1
                && unavailable.contains("builtin.health:builtin.health.virtual:health");
            self.health.record(
                crate::telemetry::LogLevel::Warn,
                "session",
                "views-not-reopened",
                std::collections::BTreeMap::from([(
                    "views".into(),
                    unavailable.into_iter().collect::<Vec<_>>().join(", "),
                )]),
            );
            self.ui.config_diagnostic = Some(
                if only_health {
                    "The Health view couldn't be reopened."
                } else {
                    "Some views from the saved session couldn't be reopened."
                }
                .into(),
            );
        }
    }
}

impl App {
    pub(in crate::app) fn restore_session(&mut self, session: PersistedSession) {
        let tutor_return = self.persistence.expecting_tutor_restore();
        let empty_rules = session.window_rules.clone();
        let paths = match self.persistence.begin_restore(
            session,
            RestoreContext {
                editor: &self.state,
                workspace: &self.workspace,
                input: &self.input,
                windows: &self.window_session,
                configuration: self.configuration.binding_revision(),
            },
            STATE_ENTRY_LIMIT,
        ) {
            Ok(Some(paths)) => paths,
            Ok(None) => {
                self.session_restore_notice = false;
                return;
            }
            Err(error) => {
                self.session_restore_notice = false;
                self.ui.config_diagnostic = Some(error);
                return;
            }
        };
        if paths.is_empty() {
            if let Err(error) = self.apply_persisted_window_rules(&empty_rules) {
                self.ui.config_diagnostic =
                    Some(format!("Couldn't restore the window layout: {error}"));
                self.session_restore_notice = false;
            } else {
                if tutor_return {
                    self.tutor.finish_return();
                    self.rebase_home_layout();
                }
                self.notify_session_restored();
            }
            return;
        }
        self.submit_restore_reads();
    }
}

impl App {
    pub(in crate::app) fn submit_restore_reads(&mut self) {
        let roots = self
            .workspace
            .roots()
            .iter()
            .map(|root| root.identity.canonical_path.clone())
            .collect::<Vec<_>>();
        while let Some(path) = self.persistence.next_restore_path() {
            match self.documents.check_capacity() {
                Ok(()) => {}
                Err(crate::files::VfsError::QueueFull) => return,
                Err(error) => {
                    self.cancel_session_restore();
                    self.show_error(error);
                    return;
                }
            }
            let Some(read) = self.persistence.restore_read(
                &path,
                RestoreContext {
                    editor: &self.state,
                    workspace: &self.workspace,
                    input: &self.input,
                    windows: &self.window_session,
                    configuration: self.configuration.binding_revision(),
                },
            ) else {
                self.cancel_session_restore();
                return;
            };
            match self.documents.read_scoped(path, roots.clone()) {
                Ok(id) => {
                    if let Err(error) = read.register(id) {
                        self.cancel_session_restore();
                        self.show_error(error);
                        return;
                    }
                }
                Err(crate::files::VfsError::QueueFull) => return,
                Err(error) => {
                    drop(read);
                    self.cancel_session_restore();
                    self.show_error(error);
                    return;
                }
            }
        }
    }
}

impl App {
    pub(in crate::app) fn cancel_session_restore(&mut self) {
        self.session_restore_notice = false;
        for id in self.persistence.cancel_restore() {
            self.documents.cancel_request(id);
        }
    }
}

impl App {
    pub(in crate::app) fn finish_session_restore(&mut self, ready: RestoreReady) {
        let tutor_return = ready.is_tutor_return();
        let result = ready
            .prepare(RestoreContext {
                editor: &self.state,
                workspace: &self.workspace,
                input: &self.input,
                windows: &self.window_session,
                configuration: self.configuration.binding_revision(),
            })
            .and_then(
                |RestorePrepared {
                     draft,
                     paths,
                     window_rules,
                     content_descriptors,
                     pinned,
                     media,
                 }| {
                    let terminals = self.terminal_session.descriptions();
                    let descriptions = NativeDescriptions {
                        signature: self.native_surface_signature(),
                        explorer_title: &self.message("explorer_title", &[]),
                        dashboard_title: &self.configuration.dashboard().identity,
                        picker_title: self
                            .ui
                            .picker
                            .as_ref()
                            .map_or("Picker", |picker| &picker.title),
                        terminals: &terminals,
                    };
                    let current = self.state.version();
                    let catalog = self.extension.contributions().version();
                    let transition = self.window_session.prepare_restore_transition(
                        draft,
                        (&current, catalog.clone()),
                        SCRATCH_LABEL,
                        descriptions,
                        &self.extension.window_loads(),
                        RestoreWindowPolicy {
                            rules: &window_rules,
                            descriptors: &content_descriptors,
                        },
                    )?;
                    let state = self
                        .window_session
                        .accept_editor_transition(transition, &current, &catalog)?;
                    Ok((state, paths, pinned, media))
                },
            );
        match result {
            Ok((state, paths, pinned, media)) => {
                *self.state = state;
                self.install_restored_media(media);
                let restore_active_wrap = self
                    .state
                    .active_view()
                    .is_some_and(|id| self.state.views[id].restored_wrap_byte.is_some());
                if !tutor_return {
                    self.tutor.finish_return();
                    self.persistence.restored_layout = true;
                }
                let cancelled_confirmation = self.extension.reset_runtime();
                if cancelled_confirmation
                    && self
                        .input
                        .prompt()
                        .is_some_and(|prompt| prompt.kind == PromptKind::PluginConfirmation)
                {
                    self.close_prompt();
                }
                self.ui.plugin_surfaces.clear();
                self.ui.private_surfaces.clear();
                self.set_dashboard_visibility(false);
                let order = paths
                    .iter()
                    .filter_map(|path| {
                        self.state
                            .buffers
                            .iter()
                            .find(|(_, buffer)| buffer.path.as_ref() == Some(path))
                            .map(|(id, _)| id)
                    })
                    .collect();
                for path in paths {
                    self.record_recent_file(path);
                }
                if !restore_active_wrap {
                    self.ensure_cursor_visible();
                }
                self.reconcile_editor_windows();
                let pinned = self
                    .state
                    .buffers
                    .iter()
                    .filter(|(_, buffer)| {
                        buffer
                            .path
                            .as_ref()
                            .is_some_and(|path| pinned.contains(path))
                    })
                    .map(|(id, _)| id)
                    .collect();
                self.window_session.restore_pins(pinned);
                self.window_session.restore_content_order(order);
                if tutor_return {
                    self.tutor.finish_return();
                    self.rebase_home_layout();
                }
                self.notify_session_restored();
            }
            Err(error) => {
                self.session_restore_notice = false;
                self.show_error(error);
            }
        }
    }
}

impl App {
    fn notify_session_restored(&mut self) {
        if std::mem::take(&mut self.session_restore_notice) {
            self.notify_message(self.message("session_restored", &[]), false);
        }
    }
}

fn outside_practice_projects(
    locations: &[crate::persistence::PersistedLocation],
) -> Vec<crate::persistence::PersistedLocation> {
    locations
        .iter()
        .filter(|location| !crate::app::tutor::in_practice_project(&location.path))
        .cloned()
        .collect()
}

impl App {
    pub(in crate::app) fn record_recent_file(&mut self, path: PathBuf) {
        if crate::app::tutor::in_practice_project(&path) {
            return;
        }
        let opened_at = self
            .clock
            .system_time()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        self.persistence
            .record_recent(path, opened_at, RECENT_FILE_LIMIT);
    }
}

#[cfg(test)]
pub(in crate::app) mod tests;
