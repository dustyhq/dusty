//! Opens and drives media without waiting for decoders on the editor thread.

mod view;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::app::App;
use crate::app::commands::{AppEffect, register};
use crate::app::windows::NavigationStamp;
use crate::editor::text::TextBuffer;
use crate::editor::{ArgumentSchema, BufferId, CommandError, CommandRegistry, ContextRequirement};
use crate::files::RecoveryBase;
use crate::ui::graphics::GraphicsSupport;
use crate::ui::{PickerPreview, PickerPreviewBody};
use dusty_media::MediaKind;
pub(super) use view::{Action, MediaView, Surface};

pub(super) enum OpenedFile {
    Text(TextBuffer),
    Media(MediaKind, u64),
}

pub(super) fn detect(path: &Path, bytes: &[u8]) -> Option<MediaKind> {
    dusty_media::detect(path, &bytes[..bytes.len().min(4096)])
}

impl OpenedFile {
    pub fn from_bytes(
        path: &Path,
        bytes: &[u8],
        prepared: Option<Box<crate::files::PreparedRead>>,
        recovery: Option<RecoveryBase>,
    ) -> Result<Self, String> {
        if let Some(kind) = detect(path, bytes) {
            return Ok(Self::Media(kind, bytes.len() as u64));
        }
        crate::app::documents::read_text(prepared, bytes, recovery)
            .map(Self::Text)
            .map_err(|error| error.to_string())
    }
}

#[derive(Default)]
pub(super) struct Media {
    views: HashMap<BufferId, MediaView>,
    pending: Option<PendingOpen>,
    support: GraphicsSupport,
}

struct PendingOpen {
    view: MediaView,
    navigation: NavigationStamp,
    destination: Destination,
}

#[derive(Clone, Copy)]
enum Destination {
    Command,
    Explorer { split: bool },
    Picker,
}

impl App {
    pub(super) fn set_media_support(&mut self, support: GraphicsSupport) {
        self.media.support = support;
    }

    pub(super) fn focused_media(&self) -> Option<BufferId> {
        let id = self.state.active_buffer_id()?;
        let window = self.state.focused_window()?;
        (self.state.buffers[id].media && self.window_session.graph().focused() == Some(window))
            .then_some(id)
    }

    fn new_media_view(
        &self,
        path: PathBuf,
        kind: MediaKind,
        bytes: u64,
        surface: Surface,
    ) -> MediaView {
        let size = (self.window_session.width(), self.window_session.height());
        let mut view = MediaView::open(
            path,
            kind,
            surface,
            self.media.support,
            size,
            self.clock.monotonic(),
        );
        view.set_byte_len(bytes);
        view
    }

    pub(super) fn queue_explorer_media(
        &mut self,
        path: PathBuf,
        kind: MediaKind,
        bytes: u64,
        navigation: NavigationStamp,
        split: bool,
    ) {
        self.queue_media(
            path,
            kind,
            bytes,
            navigation,
            Destination::Explorer { split },
        );
    }

    pub(super) fn queue_command_media(
        &mut self,
        path: PathBuf,
        kind: MediaKind,
        bytes: u64,
        navigation: NavigationStamp,
    ) {
        self.queue_media(path, kind, bytes, navigation, Destination::Command);
    }

    pub(super) fn queue_picker_media(&mut self, path: PathBuf, kind: MediaKind, bytes: u64) {
        let navigation = self
            .window_session
            .navigation_stamp(self.state.window_version(), self.state.active_view());
        self.queue_media(path, kind, bytes, navigation, Destination::Picker);
    }

    fn queue_media(
        &mut self,
        path: PathBuf,
        kind: MediaKind,
        bytes: u64,
        navigation: NavigationStamp,
        destination: Destination,
    ) {
        let view = self.new_media_view(path, kind, bytes, Surface::Tab);
        self.media.pending = Some(PendingOpen {
            view,
            navigation,
            destination,
        });
    }

    pub(super) fn cancel_pending_media(&mut self) {
        self.media.pending = None;
    }

    pub(super) fn cancel_pending_picker_media(&mut self) {
        if self
            .media
            .pending
            .as_ref()
            .is_some_and(|pending| matches!(pending.destination, Destination::Picker))
        {
            self.cancel_pending_media();
        }
    }

    pub(super) fn open_media(
        &mut self,
        path: PathBuf,
        kind: MediaKind,
        bytes: u64,
        activate: bool,
    ) -> Result<BufferId, String> {
        let mut draft = self.state.draft();
        let buffer = draft.load_media(path.clone())?;
        if activate {
            draft.show_document(buffer)?;
        }
        self.commit_editor_draft(draft, None, activate)?;
        if self.state.buffers[buffer].media && !self.media.views.contains_key(&buffer) {
            let view = self.new_media_view(path.clone(), kind, bytes, Surface::Tab);
            self.install_media(buffer, view);
        }
        self.record_recent_file(path);
        if activate {
            self.set_dashboard_visibility(false);
        }
        Ok(buffer)
    }

    pub(super) fn install_restored_media(&mut self, sources: HashMap<PathBuf, (MediaKind, u64)>) {
        self.media.pending = None;
        self.media.views.clear();
        self.ui.media.clear();
        let restored = self
            .state
            .buffers
            .iter()
            .filter_map(|(id, buffer)| {
                let path = buffer.path.as_ref()?;
                let (kind, bytes) = sources.get(path)?;
                Some((id, path.clone(), *kind, *bytes))
            })
            .collect::<Vec<_>>();
        for (id, path, kind, bytes) in restored {
            let view = self.new_media_view(path, kind, bytes, Surface::Restored);
            self.install_media(id, view);
        }
    }

    fn install_media(&mut self, buffer: BufferId, view: MediaView) {
        self.ui.media.insert(buffer, view.pane.clone());
        self.media.views.insert(buffer, view);
        self.ui.revision = self.ui.revision.wrapping_add(1);
    }

    pub(super) fn media_action(&mut self, action: Action) -> Result<(), AppEffect> {
        if let Some(id) = self.focused_media()
            && let Some(view) = self.media.views.get_mut(&id)
        {
            view.action(action, self.clock.monotonic());
        }
        Ok(())
    }

    pub(super) fn process_media(&mut self) {
        let now = self.clock.monotonic();
        let support = self.media.support;
        let size = (self.window_session.width(), self.window_session.height());
        let mut errors = Vec::new();
        if let Some(mut pending) = self.media.pending.take()
            && self.window_session.navigation_current(
                &pending.navigation,
                &self.state.window_version(),
                self.state.active_view(),
            )
        {
            if let Some(error) = pending.view.tick(now, support, size) {
                errors.push(error);
            }
            if pending.view.ready() {
                match pending.destination {
                    Destination::Explorer { .. } => {
                        self.set_explorer_focus(false);
                        self.reconcile_editor_windows();
                    }
                    Destination::Picker => self.close_picker(),
                    Destination::Command => {}
                }
                let result = (|| -> Result<(), String> {
                    let path = pending.view.path.clone();
                    let mut draft = self.state.draft();
                    if matches!(pending.destination, Destination::Explorer { split: true })
                        && self.state.active_view().is_some()
                    {
                        draft.split_document(crate::windows::PANE_DEFAULT_RATIO)?;
                    }
                    let buffer = draft.load_media(path.clone())?;
                    draft.show_document(buffer)?;
                    self.commit_editor_draft(draft, None, true)?;
                    if self.state.buffers[buffer].media && !self.media.views.contains_key(&buffer) {
                        self.install_media(buffer, pending.view);
                    }
                    self.record_recent_file(path);
                    self.set_dashboard_visibility(false);
                    Ok(())
                })();
                if let Err(error) = result {
                    self.show_error(error);
                }
            } else {
                if !self.ui.media_open_hint && pending.view.pane.hint == Some(view::LOADING) {
                    self.ui.media_open_hint = true;
                }
                self.media.pending = Some(pending);
            }
        }
        if self.media.pending.is_none() && self.ui.media_open_hint {
            self.ui.media_open_hint = false;
        }
        let state = &*self.state;
        self.media
            .views
            .retain(|id, _| state.buffers.contains_key(*id));
        if self.ui.media.len() != self.media.views.len() {
            self.ui
                .media
                .retain(|id, _| state.buffers.contains_key(*id));
        }
        for (id, view) in &mut self.media.views {
            let target = state
                .views
                .iter()
                .find_map(|(view, entry)| {
                    (entry.buffer == *id)
                        .then(|| crate::ui::view_pane_viewport(state, &self.ui, view))
                        .flatten()
                })
                .map_or(size, |rect| (rect.width, rect.height));
            if let Some(error) = view.tick(now, support, target) {
                errors.push(error);
            }
            if self.ui.media.get(id) != Some(&view.pane) {
                self.ui.media.insert(*id, view.pane.clone());
                self.ui.revision = self.ui.revision.wrapping_add(1);
            }
        }
        if let Some((title, preview)) = &mut self.search.preview_media {
            let target = self
                .ui
                .surface_content
                .picker
                .as_ref()
                .map_or((40, 12), |rect| {
                    let right = rect.outer.x + rect.outer.width - 1;
                    let left = rect.divider.unwrap_or(rect.outer.x) + 2;
                    (right.saturating_sub(left), rect.preview_rows)
                });
            if let Some(error) = preview.tick(now, support, target) {
                errors.push(error);
            }
            if preview.ready() {
                let shown = PickerPreview {
                    title: title.clone(),
                    body: PickerPreviewBody::Media(preview.pane.clone()),
                };
                if self.search.preview.as_ref() != Some(&shown) {
                    self.search.placeholder = None;
                    self.search.preview = Some(shown);
                    self.sync_picker_ui();
                }
            }
        }
        self.update_picker_loading_hint();
        for error in errors {
            self.health.record(
                crate::telemetry::LogLevel::Warn,
                "media",
                "decode",
                [("error".into(), error)].into(),
            );
        }
    }

    pub(super) fn start_media_preview(
        &mut self,
        id: crate::files::RequestId,
        path: &Path,
        bytes: &[u8],
    ) -> bool {
        if self
            .search
            .preview_read
            .is_none_or(|(expected, _)| expected != id)
            || self.search.preview_scope.as_ref()
                != Some(&(
                    self.workspace.version(),
                    self.configuration.binding_revision(),
                ))
        {
            return false;
        }
        let Some(kind) = detect(path, bytes) else {
            return false;
        };
        let title = self
            .search
            .preview
            .as_ref()
            .map_or_else(String::new, |preview| preview.title.clone());
        let now = self.clock.monotonic();
        let size = self
            .ui
            .surface_content
            .picker
            .as_ref()
            .map_or((40, 12), |rect| {
                let right = rect.outer.x + rect.outer.width - 1;
                (
                    right.saturating_sub(rect.divider.unwrap_or(rect.outer.x) + 2),
                    rect.preview_rows,
                )
            });
        let mut view = MediaView::open(
            path.to_owned(),
            kind,
            Surface::Preview,
            self.media.support,
            size,
            now,
        );
        view.set_byte_len(bytes.len() as u64);
        self.search.preview_read = None;
        self.search.preview_media = Some((title, view));
        true
    }

    pub(super) fn media_wait(&self) -> Option<Duration> {
        let now = self.clock.monotonic();
        self.media
            .views
            .values()
            .chain(self.media.pending.iter().map(|pending| &pending.view))
            .chain(self.search.preview_media.iter().map(|(_, view)| view))
            .filter_map(|view| view.wait(now))
            .min()
    }
}

pub(super) fn register_commands(
    registry: &mut CommandRegistry<AppEffect>,
) -> Result<(), CommandError> {
    for (id, title, action) in [
        ("media.toggle", "Play or pause", Action::Toggle),
        ("media.zoom_in", "Zoom in", Action::Zoom(1.25)),
        ("media.zoom_out", "Zoom out", Action::Zoom(0.8)),
        ("media.fit", "Fit picture or go to start", Action::Fit),
        (
            "media.left",
            "Pan left or go back 5 seconds",
            Action::Move(-1, 0),
        ),
        (
            "media.right",
            "Pan right or go forward 5 seconds",
            Action::Move(1, 0),
        ),
        ("media.up", "Pan up or turn volume up", Action::Move(0, -1)),
        (
            "media.down",
            "Pan down or turn volume down",
            Action::Move(0, 1),
        ),
        ("media.pan_up", "Pan up", Action::Pan(-1)),
        ("media.pan_down", "Pan down", Action::Pan(1)),
        ("media.mute", "Mute or unmute", Action::Mute),
        ("media.loop", "Turn looping on or off", Action::Loop),
    ] {
        register(
            registry,
            id,
            title,
            ContextRequirement::Application,
            ArgumentSchema::default(),
            move |_| AppEffect::Media(action),
        )?;
    }
    for digit in 1..=9 {
        register(
            registry,
            &format!("media.jump_{digit}"),
            &format!("Jump to {} %", digit * 10),
            ContextRequirement::Application,
            ArgumentSchema::default(),
            move |_| AppEffect::Media(Action::Jump(digit * 10)),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
