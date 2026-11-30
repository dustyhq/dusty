//! File navigation requests and cursor destinations.

use crate::app::App;
use crate::app::commands::DiagnosticFilter;
use crate::app::persistence::CHANGE_LIMIT;
use crate::app::persistence::JUMP_LIMIT;
use crate::app::picker::MatcherSource;
use crate::editor::EditorOperation;
use crate::editor::EditorTransaction;
use crate::editor::Precondition;
use crate::editor::UndoPolicy;
use crate::editor::text::ByteOffset;
use crate::editor::text::ByteRange;
use crate::editor::text::PositionCodec;
use crate::editor::text::PositionEncoding;
use crate::language::lsp::path_from_file_uri;
use crate::persistence::PersistedLocation;
use std::path::Path;
use std::path::PathBuf;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(in crate::app) enum NavigationOrigin {
    Editor,
    Picker,
    Debugger,
}

pub(in crate::app) struct LspNavigation {
    pub(super) range: crate::language::lsp::LspRange,
    pub(super) encoding: PositionEncoding,
    pub(in crate::app) workspace: crate::app::workspace::WorkspaceVersion,
    window: crate::app::windows::NavigationStamp,
    source: Option<(
        crate::editor::BufferId,
        ByteOffset,
        crate::editor::text::TextVersion,
    )>,
}

impl LspNavigation {
    fn source(
        app: &App,
    ) -> Option<(
        crate::editor::BufferId,
        ByteOffset,
        crate::editor::text::TextVersion,
    )> {
        let view = app.state.views.get(app.state.active_view()?)?;
        let text = &app.state.buffers.get(view.buffer)?.text;
        Some((view.buffer, view.cursor, text.source_version()))
    }

    pub(in crate::app) fn is_current(&self, app: &App, id: crate::files::RequestId) -> bool {
        app.language.latest_navigation_read() == Some(id)
            && self.source == Self::source(app)
            && app.window_session.navigation_current(
                &self.window,
                &app.state.window_version(),
                app.state.active_view(),
            )
    }
}

impl App {
    pub(in crate::app) fn navigate_byte_location(
        &mut self,
        uri: &str,
        range: ByteRange,
        origin: NavigationOrigin,
    ) {
        let Some((buffer, _)) = self.state.buffers.iter().find(|(id, buffer)| {
            crate::app::diagnostics::document_uri(*id, buffer.path.as_deref()) == uri
        }) else {
            let Some(path) = path_from_file_uri(uri) else {
                self.finish_navigation(origin);
                return;
            };
            let roots = self
                .workspace
                .roots()
                .iter()
                .map(|root| root.identity.canonical_path.clone())
                .collect();
            match self.documents.read_scoped(path, roots) {
                Ok(id) => {
                    self.track_navigation(origin, id);
                    self.search.register_byte_navigation(id, range, None);
                }
                Err(error) => self.fail_navigation(origin, error),
            }
            return;
        };
        self.finish_navigation(origin);
        let transaction = self.transaction_id();
        match self
            .state
            .prepare_document_location(buffer, range.start, transaction)
            .and_then(|draft| self.commit_editor_draft(draft, None, false))
        {
            Ok(()) => self.ensure_cursor_visible(),
            Err(error) => self.show_error(error),
        }
    }
}

impl App {
    pub(in crate::app) fn navigate_lsp_location_encoded(
        &mut self,
        location: &crate::language::lsp::LspLocation,
        encoding: PositionEncoding,
    ) {
        self.navigate_location_encoded(location, encoding, NavigationOrigin::Editor);
    }
}

impl App {
    pub(in crate::app) fn navigate_location_encoded(
        &mut self,
        location: &crate::language::lsp::LspLocation,
        encoding: PositionEncoding,
        origin: NavigationOrigin,
    ) {
        let Some(path) = path_from_file_uri(&location.uri) else {
            self.fail_navigation(
                origin,
                self.message("lsp_invalid_uri", &[("uri", location.uri.clone())]),
            );
            return;
        };
        self.record_jump();
        let Some((buffer_id, buffer)) = self
            .state
            .buffers
            .iter()
            .find(|(_, buffer)| buffer.path.as_ref() == Some(&path))
        else {
            let roots = self
                .workspace
                .roots()
                .iter()
                .map(|root| root.identity.canonical_path.clone())
                .collect();
            match self.documents.read_language_location(path, roots) {
                Ok(id) => {
                    if origin != NavigationOrigin::Editor {
                        self.track_navigation(origin, id);
                    }
                    let navigation = LspNavigation {
                        range: location.range.clone(),
                        encoding,
                        workspace: self.workspace.version(),
                        window: self.window_session.navigation_stamp(
                            self.state.window_version(),
                            self.state.active_view(),
                        ),
                        source: LspNavigation::source(self),
                    };
                    self.language.register_navigation_read(id, navigation);
                }
                Err(error) => self.fail_navigation(origin, error),
            }
            return;
        };
        let Ok(position) = PositionCodec::new(&buffer.text).lsp_to_byte(
            location.range.start.line,
            location.range.start.character,
            encoding,
        ) else {
            self.fail_navigation(origin, self.message("lsp_invalid_position", &[]));
            return;
        };
        self.finish_navigation(origin);
        if let Ok(view) = self.state.show_buffer(buffer_id) {
            let transaction = EditorTransaction::new(self.transaction_id())
                .with_precondition(Precondition::ViewDisplays {
                    view,
                    buffer: buffer_id,
                })
                .with_operation(EditorOperation::SetCursor { view, position })
                .with_undo_policy(UndoPolicy::Ignore);
            if let Err(error) = self.state.apply_transaction(&transaction) {
                self.show_error(error);
            } else {
                self.ensure_cursor_visible();
            }
        }
    }
}

impl App {
    pub(in crate::app) fn current_persisted_location(&self) -> Option<PersistedLocation> {
        let view = self.state.views.get(self.state.active_view()?)?;
        let buffer = self.state.buffers.get(view.buffer)?;
        Some(PersistedLocation {
            path: buffer.path.clone()?,
            byte: view.cursor.get(),
            line: buffer.text.byte_to_line(view.cursor).ok(),
            anchor: view
                .selection
                .map_or(view.cursor.get(), |selection| selection.anchor.get()),
            scroll_line: view.scroll_line,
            scroll_column: view.scroll_column,
        })
    }
}

impl App {
    /// Remember where the cursor is before it jumps, for `ctrl-o`.
    pub(in crate::app) fn record_jump(&mut self) {
        self.language.supersede_navigation();
        if let Some(location) = self.current_persisted_location() {
            self.persistence
                .record_location(location, false, JUMP_LIMIT);
        }
    }
}

impl App {
    /// `ctrl-o` (back) and `ctrl-i` (forward) through the jump list.
    pub(in crate::app) fn walk_jumps(&mut self, back: bool) {
        self.language.supersede_navigation();
        let current = self.current_persisted_location();
        let maximum = JUMP_LIMIT;
        if let Some(location) = self.persistence.walk_jumps(current, back, maximum) {
            self.go_to_persisted_location(location, NavigationOrigin::Editor);
        }
    }
}

impl App {
    pub(in crate::app) fn push_change_location(&mut self) {
        if let Some(location) = self.current_persisted_location() {
            self.persistence
                .record_location(location, true, CHANGE_LIMIT);
        }
    }
}

impl App {
    pub(in crate::app) fn finish_navigation(&mut self, origin: NavigationOrigin) {
        if origin == NavigationOrigin::Picker {
            self.close_picker();
        }
    }

    pub(in crate::app) fn fail_navigation(
        &mut self,
        origin: NavigationOrigin,
        error: impl std::fmt::Display,
    ) {
        self.finish_navigation(origin);
        self.show_error(error);
    }

    pub(in crate::app) fn track_navigation(
        &mut self,
        origin: NavigationOrigin,
        id: crate::files::RequestId,
    ) {
        self.remember_navigation_read(id);
        if origin == NavigationOrigin::Picker {
            self.picker_open = Some(id);
            if self.ui.picker.is_none() {
                self.sync_picker_ui();
            }
        }
    }

    pub(in crate::app) fn remember_navigation_read(&mut self, id: crate::files::RequestId) {
        self.navigation_reads.insert(
            id,
            (
                self.window_session
                    .navigation_stamp(self.state.window_version(), self.state.active_view()),
                self.input.capture_epoch(),
            ),
        );
    }
}

impl App {
    pub(in crate::app) fn navigate_matcher_source(
        &mut self,
        mut source: MatcherSource,
        origin: NavigationOrigin,
    ) {
        if !source.path.is_absolute() {
            self.fail_navigation(origin, self.message("navigation_outside_workspace", &[]));
            return;
        }
        if let Some((buffer, document)) = self
            .state
            .buffers
            .iter()
            .find(|(_, buffer)| buffer.path.as_ref() == Some(&source.path))
        {
            let position = PositionCodec::new(&document.text)
                .lsp_to_byte(source.line, source.column, source.encoding)
                .unwrap_or(ByteOffset(0));
            self.finish_navigation(origin);
            let transaction = self.transaction_id();
            match self
                .state
                .prepare_document_location(buffer, position, transaction)
                .and_then(|draft| self.commit_editor_draft(draft, None, false))
            {
                Ok(()) => {
                    self.set_dashboard_visibility(false);
                    self.ensure_cursor_visible();
                }
                Err(error) => self.show_error(error),
            }
            return;
        }
        let mut roots: Vec<_> = self
            .workspace
            .roots()
            .iter()
            .map(|root| root.identity.canonical_path.clone())
            .collect();
        // A debugger frame in a library or the toolchain opens too, read-only, as definitions do.
        if !roots.iter().any(|root| source.path.starts_with(root)) {
            if let Ok(real) = crate::files::canonicalize(&source.path) {
                source.path = real;
            }
            roots.extend(source.path.parent().map(std::path::Path::to_owned));
        }
        match self.documents.read_scoped(source.path.clone(), roots) {
            Ok(id) => {
                self.track_navigation(origin, id);
                self.search.register_matcher_navigation(id, source);
            }
            Err(error) => self.fail_navigation(origin, error),
        }
    }
}

impl App {
    pub(in crate::app) fn navigate_recent_file(&mut self, path: PathBuf, origin: NavigationOrigin) {
        let roots = self
            .workspace
            .roots()
            .iter()
            .map(|root| root.identity.canonical_path.clone())
            .collect::<Vec<_>>();
        if !path.is_absolute() || !roots.iter().any(|root| path.starts_with(root)) {
            self.fail_navigation(origin, self.message("navigation_outside_workspace", &[]));
            return;
        }
        self.record_jump();
        let existing = self
            .state
            .buffers
            .iter()
            .find(|(_, buffer)| buffer.path.as_ref() == Some(&path))
            .map(|(id, _)| id);
        if let Some(buffer) = existing {
            self.finish_navigation(origin);
            match self.state.show_buffer(buffer) {
                Ok(_) => self.finish_recent_open(path),
                Err(error) => self.show_error(error),
            }
            return;
        }
        match self.documents.read_scoped(path, roots) {
            Ok(id) => {
                self.track_navigation(origin, id);
                self.persistence.register_navigation_read(id, None);
            }
            Err(error) => self.fail_navigation(origin, error),
        }
    }

    pub(super) fn finish_recent_open(&mut self, path: PathBuf) {
        self.record_recent_file(path);
        self.set_dashboard_visibility(false);
    }

    pub(in crate::app) fn navigate_persisted_location(
        &mut self,
        location: PersistedLocation,
        origin: NavigationOrigin,
    ) {
        if !location.path.is_absolute()
            || !self
                .workspace
                .roots()
                .iter()
                .any(|root| location.path.starts_with(&root.identity.canonical_path))
        {
            self.fail_navigation(origin, self.message("navigation_outside_workspace", &[]));
            return;
        }
        self.record_jump();
        self.go_to_persisted_location(location, origin);
    }
}

impl App {
    fn go_to_persisted_location(&mut self, location: PersistedLocation, origin: NavigationOrigin) {
        let mut roots: Vec<_> = self
            .workspace
            .roots()
            .iter()
            .map(|root| root.identity.canonical_path.clone())
            .collect();
        // An open file was let in already, even when it is outside the project.
        let existing = self
            .state
            .buffers
            .iter()
            .find(|(_, buffer)| buffer.path.as_ref() == Some(&location.path))
            .map(|(id, _)| id);
        if let Some(buffer) = existing {
            if origin == NavigationOrigin::Picker {
                self.finish_navigation(origin);
                match self.state.show_buffer(buffer) {
                    Ok(view) => self.finish_persisted_navigation(buffer, view, &location),
                    Err(error) => self.show_error(error),
                }
                return;
            }
            roots.extend(location.path.parent().map(Path::to_path_buf));
        }
        match self.documents.read_scoped(location.path.clone(), roots) {
            Ok(id) => {
                self.track_navigation(origin, id);
                self.persistence
                    .register_navigation_read(id, Some(location));
            }
            Err(error) => self.fail_navigation(origin, error),
        }
    }
}

impl App {
    pub(super) fn finish_persisted_navigation(
        &mut self,
        buffer: crate::editor::BufferId,
        view: crate::editor::ViewId,
        location: &PersistedLocation,
    ) {
        let length = self.state.buffers[buffer].text.len_bytes();
        let clamp = |offset: usize| {
            let mut offset = offset.min(length);
            while !self.state.buffers[buffer]
                .text
                .is_char_boundary(ByteOffset(offset))
            {
                offset -= 1;
            }
            ByteOffset(offset)
        };
        let cursor = clamp(location.byte);
        let anchor = clamp(location.anchor);
        let selection = (anchor != cursor).then_some(crate::editor::Selection {
            anchor,
            head: cursor,
            kind: crate::editor::SelectionKind::Character,
        });
        let transaction = EditorTransaction::new(self.transaction_id())
            .with_operation(EditorOperation::SetCursor {
                view,
                position: cursor,
            })
            .with_operation(EditorOperation::SetSelection { view, selection })
            .with_undo_policy(UndoPolicy::Ignore);
        if let Err(error) = self.state.apply_transaction(&transaction) {
            self.show_error(error);
            return;
        }
        self.state.views[view].scroll_line = location.scroll_line.min(
            self.state.buffers[buffer]
                .text
                .len_lines()
                .saturating_sub(1),
        );
        self.state.views[view].scroll_wrap_row = 0;
        self.state.views[view].scroll_column = location.scroll_column;
        self.set_dashboard_visibility(false);
        self.ensure_cursor_visible();
    }
}

impl App {
    pub(in crate::app) fn navigate_diagnostic(
        &mut self,
        direction: i8,
        filter: DiagnosticFilter,
        count: u64,
    ) {
        let Some(view_id) = self.state.active_view() else {
            return;
        };
        let view = &self.state.views[view_id];
        let buffer_id = view.buffer;
        let cursor = view.cursor;
        let uri = crate::app::diagnostics::document_uri(
            buffer_id,
            self.state.buffers[buffer_id].path.as_deref(),
        );
        self.diagnostics.clear_stale_documents(&self.state);
        let Some(key) =
            self.diagnostics
                .adjacent(&uri, cursor, direction, filter.severities(), count)
        else {
            self.show_error(self.message("diagnostic_none", &[]));
            return;
        };
        let Some(target) = self.diagnostics.resolve(&key, &self.state) else {
            self.sync_ui_diagnostics();
            return;
        };
        let position = target.range.start;
        let transaction = EditorTransaction::new(self.transaction_id())
            .with_precondition(Precondition::ViewDisplays {
                view: view_id,
                buffer: buffer_id,
            })
            .with_operation(EditorOperation::SetCursor {
                view: view_id,
                position,
            })
            .with_undo_policy(UndoPolicy::Ignore);
        let result = self
            .state
            .prepare_transaction(&transaction)
            .map_err(|e| e.to_string())
            .and_then(|draft| self.commit_editor_draft(draft, None, false));
        if let Err(error) = result {
            self.show_error(error);
        } else {
            self.diagnostics
                .expand(key, filter.severities(), &self.state);
            self.sync_ui_diagnostics();
            self.clear_notice();
            self.ensure_cursor_visible();
        }
    }
}
