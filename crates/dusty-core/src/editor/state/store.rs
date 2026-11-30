//! Editor resource storage and active views.

use crate::editor::EditorEvent;
use crate::editor::state::EditingPolicy;
use crate::editor::state::buffer::{Buffer, BufferOrigin};
use crate::editor::state::events::EditorEvents;
use crate::editor::state::id::{BufferId, ViewId};
use crate::editor::state::registers::RegisterStore;
use crate::editor::state::view::{EditorMode, View};
use crate::editor::text::{Affinity, BufferRevision, ByteOffset, ByteRange, TextBuffer};
use crate::windows::{ContentId, WindowGraph, WorkspaceTabId};
use slotmap::SlotMap;
use std::collections::HashMap;
use std::path::PathBuf;

/// Opaque identity/revision of editor-owned window topology. Transaction clones
/// preserve identity; independently constructed editor states do not.
#[derive(Clone, Debug)]
pub struct EditorWindowVersion {
    identity: std::sync::Arc<()>,
    snapshot: std::sync::Arc<()>,
    revision: Option<u64>,
}
impl PartialEq for EditorWindowVersion {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.identity, &other.identity)
            && std::sync::Arc::ptr_eq(&self.snapshot, &other.snapshot)
            && self.revision == other.revision
    }
}
impl Eq for EditorWindowVersion {}
impl EditorWindowVersion {
    pub fn same_editor(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.identity, &other.identity)
    }
    #[must_use]
    pub const fn revision(&self) -> Option<u64> {
        self.revision
    }
}

/// An editor-created immutable source view. Callers cannot pair one editor's
/// revision ticket with another editor's stores, or supply mutable authority.
pub struct EditorTopology<'a> {
    state: &'a EditorState,
    version: EditorWindowVersion,
}
impl<'a> From<&'a EditorState> for EditorTopology<'a> {
    fn from(state: &'a EditorState) -> Self {
        Self {
            state,
            version: state.window_version(),
        }
    }
}
impl<'a> EditorTopology<'a> {
    pub fn state(&self) -> &'a EditorState {
        self.state
    }
    pub fn workspace_root(&self) -> &'a std::path::Path {
        &self.state.workspace_root
    }
    pub fn buffers(&self) -> &'a SlotMap<BufferId, Buffer> {
        &self.state.buffers
    }
    pub fn views(&self) -> &'a SlotMap<ViewId, View> {
        &self.state.views
    }
    pub fn graph(&self) -> &'a WindowGraph {
        &self.state.graph
    }
    pub fn active_tab(&self) -> Option<WorkspaceTabId> {
        self.state.active_tab()
    }
    pub fn version(&self) -> &EditorWindowVersion {
        &self.version
    }
    pub fn window_revision(&self) -> Option<u64> {
        self.version.revision()
    }
}

/// A view zoomed into its own tab, and where it came from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Zoom {
    pub(super) tab: WorkspaceTabId,
    pub(super) origin_tab: WorkspaceTabId,
    pub(super) origin_view: ViewId,
}

#[cfg_attr(not(any(test, feature = "test-support")), derive(Clone))]
#[derive(Debug)]
pub struct EditorState {
    pub events: EditorEvents,
    window_identity: std::sync::Arc<()>,
    window_snapshot: std::sync::Arc<()>,
    editor_snapshot: std::sync::Arc<()>,
    pub workspace_root: PathBuf,
    /// The repository a linked worktree belongs to, for showing with its name.
    pub workspace_repository: Option<String>,
    pub buffers: SlotMap<BufferId, Buffer>,
    pub views: SlotMap<ViewId, View>,
    pub graph: WindowGraph,
    pub(in crate::editor) buffer_contents: HashMap<BufferId, ContentId>,
    pub(in crate::editor) graph_views: HashMap<ViewId, crate::windows::ViewId>,
    pub registers: RegisterStore,
    pub policy: EditingPolicy,
    /// Where undo history is saved next to each file's text, when it is kept.
    pub undo_directory: Option<PathBuf>,
    pub undo_maximum_bytes: usize,
    pub(super) zoom: Option<Zoom>,
    /// A buffer that keeps its window, such as the agent panel's: files open beside it,
    /// never over it, and buffer cycling skips it.
    pub kept_buffer: Option<BufferId>,
    pub(super) window_revision: u64,
    window_revision_exhausted: bool,
    layout_revision: Option<u64>,
}

#[cfg(any(test, feature = "test-support"))]
thread_local! { static EDITOR_CLONES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
#[cfg(any(test, feature = "test-support"))]
impl Clone for EditorState {
    fn clone(&self) -> Self {
        EDITOR_CLONES.with(|n| n.set(n.get() + 1));
        Self {
            events: self.events.clone(),
            window_identity: self.window_identity.clone(),
            window_snapshot: self.window_snapshot.clone(),
            editor_snapshot: self.editor_snapshot.clone(),
            workspace_root: self.workspace_root.clone(),
            workspace_repository: self.workspace_repository.clone(),
            buffers: self.buffers.clone(),
            views: self.views.clone(),
            graph: self.graph.clone(),
            buffer_contents: self.buffer_contents.clone(),
            graph_views: self.graph_views.clone(),
            registers: self.registers.clone(),
            policy: self.policy,
            undo_directory: self.undo_directory.clone(),
            undo_maximum_bytes: self.undo_maximum_bytes,
            zoom: self.zoom,
            kept_buffer: self.kept_buffer,
            window_revision: self.window_revision,
            window_revision_exhausted: self.window_revision_exhausted,
            layout_revision: self.layout_revision,
        }
    }
}

impl EditorState {
    pub fn set_workspace_root(&mut self, root: PathBuf) {
        if self.workspace_root != root {
            self.workspace_repository = None;
            self.events
                .push(EditorEvent::WorkspaceChanged { root: root.clone() });
            self.workspace_root = root;
            self.mark_window_changed();
        }
    }

    #[must_use]
    pub fn new(workspace_root: PathBuf) -> Self {
        Self {
            events: EditorEvents::default(),
            window_identity: std::sync::Arc::new(()),
            window_snapshot: std::sync::Arc::new(()),
            editor_snapshot: std::sync::Arc::new(()),
            workspace_repository: None,
            workspace_root,
            buffers: SlotMap::with_key(),
            views: SlotMap::with_key(),
            graph: WindowGraph::default(),
            buffer_contents: HashMap::new(),
            graph_views: HashMap::new(),
            registers: RegisterStore::default(),
            policy: EditingPolicy::default(),
            undo_directory: None,
            undo_maximum_bytes: 0,
            zoom: None,
            kept_buffer: None,
            window_revision: 0,
            window_revision_exhausted: false,
            layout_revision: Some(0),
        }
    }

    /// Capture the source identity and current topology revision without copying stores.
    #[must_use]
    pub fn window_version(&self) -> EditorWindowVersion {
        EditorWindowVersion {
            identity: self.window_identity.clone(),
            snapshot: self.window_snapshot.clone(),
            revision: self.window_revision(),
        }
    }

    /// Exact source-owned gate for universal-window reconciliation.
    ///
    /// Exhaustion returns `None`; window creation and projections fail closed.
    #[must_use]
    pub const fn window_revision(&self) -> Option<u64> {
        if self.window_revision_exhausted {
            None
        } else {
            Some(self.window_revision)
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_clone_count() -> usize {
        EDITOR_CLONES.with(std::cell::Cell::get)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn exhaust_window_source_for_test(&mut self) {
        self.window_revision = u64::MAX;
        self.mark_window_changed();
    }

    pub fn mark_editor_changed(&mut self) {
        self.editor_snapshot = std::sync::Arc::new(());
    }

    pub fn mark_window_changed(&mut self) {
        self.window_snapshot = std::sync::Arc::new(());
        self.mark_editor_changed();
        match self.window_revision.checked_add(1) {
            Some(revision) => self.window_revision = revision,
            None => self.window_revision_exhausted = true,
        }
    }

    /// Editor pane and tab changes, independent of native surfaces and dirty indicators.
    #[must_use]
    pub const fn layout_revision(&self) -> Option<u64> {
        self.layout_revision
    }

    pub(super) fn mark_layout_changed(&mut self) {
        self.layout_revision = self
            .layout_revision
            .and_then(|revision| revision.checked_add(1));
        self.mark_window_changed();
    }

    pub fn set_buffer_dirty(&mut self, buffer: BufferId, dirty: bool) -> bool {
        let Some(target) = self.buffers.get_mut(buffer) else {
            return false;
        };
        if target.dirty != dirty {
            target.dirty = dirty;
            self.mark_window_changed();
        }
        true
    }

    pub fn set_buffer_path_and_dirty(
        &mut self,
        buffer: BufferId,
        path: Option<PathBuf>,
        dirty: bool,
    ) -> bool {
        let Some(target) = self.buffers.get_mut(buffer) else {
            return false;
        };
        let path_changed = target.path != path;
        let dirty_changed = target.dirty != dirty;
        target.path = path;
        target.dirty = dirty;
        if path_changed {
            self.mark_layout_changed();
        } else if dirty_changed {
            self.mark_window_changed();
        }
        true
    }

    pub fn remove_buffer(&mut self, buffer: BufferId) -> Option<Buffer> {
        if let Some(content) = self.buffer_contents.get(&buffer).copied() {
            if self.graph.content(content).is_some() && self.graph.remove_content(content).is_err()
            {
                return None;
            }
            self.buffer_contents.remove(&buffer);
        }
        let removed = self.buffers.remove(buffer);
        if removed.is_some() {
            self.events.push(EditorEvent::BufferClosed { buffer });
            self.mark_window_changed();
        }
        removed
    }

    pub fn mark_buffer_saved_as(
        &mut self,
        buffer: BufferId,
        revision: BufferRevision,
        bytes: Vec<u8>,
        path: Option<PathBuf>,
    ) -> bool {
        self.publish_buffer_saved(buffer, revision, |target| {
            target.mark_saved_as(revision, bytes, path);
        })
    }

    pub(in crate::editor) fn publish_buffer_saved(
        &mut self,
        buffer: BufferId,
        revision: BufferRevision,
        publish: impl FnOnce(&mut Buffer),
    ) -> bool {
        let Some(target) = self.buffers.get_mut(buffer) else {
            return false;
        };
        let before_path = target.path.clone();
        let before_dirty = target.dirty;
        publish(target);
        self.events.push(EditorEvent::BufferSaved {
            buffer,
            revision,
            path: target.path.clone(),
        });
        if target.path != before_path {
            self.mark_layout_changed();
        } else if target.dirty != before_dirty {
            self.mark_window_changed();
        } else {
            self.mark_editor_changed();
        }
        true
    }

    pub fn load_hidden_text(
        &mut self,
        text: TextBuffer,
        path: PathBuf,
    ) -> Result<BufferId, String> {
        if let Some((id, _)) = self
            .buffers
            .iter()
            .find(|(_, b)| b.path.as_ref() == Some(&path))
        {
            return Ok(id);
        }
        let buffer = self.file_buffer(text, path);
        self.register_hidden_buffer(buffer)
    }

    pub(in crate::editor) fn load_hidden_media(
        &mut self,
        path: PathBuf,
    ) -> Result<BufferId, String> {
        let mut buffer = Buffer::new(TextBuffer::from_text(""), Some(path));
        buffer.media = true;
        buffer.read_only = true;

        if let Some((id, _)) = self
            .buffers
            .iter()
            .find(|(_, existing)| existing.path == buffer.path)
        {
            return Ok(id);
        }
        self.register_hidden_buffer(buffer)
    }

    fn register_hidden_buffer(&mut self, buffer: Buffer) -> Result<BufferId, String> {
        let buffer = self.buffers.insert(buffer);
        if let Err(error) = self.register_window_content() {
            self.buffers.remove(buffer);
            return Err(error.to_string());
        }
        self.events.push(EditorEvent::BufferOpened { buffer });
        self.mark_window_changed();
        Ok(buffer)
    }

    pub fn open_virtual_read_only(
        &mut self,
        text: TextBuffer,
        owner: String,
        load_id: u64,
        document: u64,
        revision: u64,
    ) -> Result<(BufferId, ViewId), &'static str> {
        let mut target = Buffer::new(text, None);
        target.read_only = true;
        target.origin = BufferOrigin::VirtualReadOnly {
            owner,
            load_id,
            document,
            revision,
        };
        let buffer = self.buffers.insert(target);
        let view = self.views.insert(View::new(buffer));
        if let Err(error) = self.show_view(view) {
            self.remove_view(view)?;
            if let Some(content) = self.buffer_contents.remove(&buffer) {
                self.graph
                    .remove_content(content)
                    .map_err(|_| "new buffer content is still viewed")?;
            }
            self.buffers.remove(buffer);
            return Err(error);
        }
        Ok((buffer, view))
    }

    pub fn replace_virtual_read_only(
        &mut self,
        buffer: BufferId,
        expected_revision: u64,
        revision: u64,
        text: TextBuffer,
    ) -> bool {
        let Some(target) = self.buffers.get_mut(buffer) else {
            return false;
        };
        let BufferOrigin::VirtualReadOnly {
            owner,
            load_id,
            document,
            revision: current,
        } = target.origin.clone()
        else {
            return false;
        };
        if current != expected_revision || revision != expected_revision.saturating_add(1) {
            return false;
        }
        let mut replacement = Buffer::new(text, None);
        replacement.read_only = true;
        replacement.virtual_title = target.virtual_title.clone();
        replacement.virtual_language = target.virtual_language.clone();
        replacement.origin = BufferOrigin::VirtualReadOnly {
            owner,
            load_id,
            document,
            revision,
        };
        let previous = std::mem::replace(target, replacement).text;
        self.events.push(EditorEvent::BufferReloaded { buffer });
        let text = &target.text;
        let len = text.len_bytes();
        for (_, view) in self
            .views
            .iter_mut()
            .filter(|(_, view)| view.buffer == buffer)
        {
            if !view.leave_insert_without_commit(&previous) {
                view.clear_editing_state();
                if view.mode == EditorMode::Multi {
                    view.mode = EditorMode::Normal;
                }
            }
            view.cursor = ByteOffset(view.cursor.get().min(len));
            while !text.is_char_boundary(view.cursor) {
                view.cursor = ByteOffset(view.cursor.get().saturating_sub(1));
            }
            view.selection = view.selection.filter(|selection| {
                selection.anchor.get() <= len
                    && selection.head.get() <= len
                    && text.is_char_boundary(selection.anchor)
                    && text.is_char_boundary(selection.head)
            });
            if let Some(selection) = &mut view.selection {
                selection.head = view.cursor;
            }
            view.scroll_line = view.scroll_line.min(text.len_lines().saturating_sub(1));
            view.scroll_wrap_row = 0;
        }
        self.mark_editor_changed();
        true
    }

    pub(super) fn file_buffer(&self, text: TextBuffer, path: PathBuf) -> Buffer {
        let prepared = text.has_disk_snapshot();
        let mut buffer = Buffer::new(text, Some(path));
        if !prepared && let Some(directory) = &self.undo_directory {
            buffer.restore_undo_history(directory, self.undo_maximum_bytes);
        }
        buffer
    }

    pub fn open_text(
        &mut self,
        text: TextBuffer,
        path: Option<PathBuf>,
    ) -> Result<(BufferId, ViewId), &'static str> {
        if let Some(path) = path.as_ref()
            && let Some((buffer, _)) = self
                .buffers
                .iter()
                .find(|(_, buffer)| buffer.path.as_ref() == Some(path))
        {
            if let Some((view, _)) = self.views.iter().find(|(_, view)| view.buffer == buffer) {
                self.show_view(view)?;
                return Ok((buffer, view));
            }
            let view = self
                .views
                .insert(self.buffers[buffer].restored_view(buffer));
            if let Err(error) = self.show_view(view) {
                self.remove_view(view)?;
                return Err(error);
            }
            return Ok((buffer, view));
        }
        let buffer = match path {
            Some(path) => self.file_buffer(text, path),
            None => Buffer::new(text, None),
        };
        let buffer = self.buffers.insert(buffer);
        let view = self.views.insert(View::new(buffer));
        if let Err(error) = self.show_view(view) {
            self.remove_view(view)?;
            if let Some(content) = self.buffer_contents.remove(&buffer) {
                self.graph
                    .remove_content(content)
                    .map_err(|_| "new buffer content is still viewed")?;
            }
            self.buffers.remove(buffer);
            return Err(error);
        }
        self.events.push(EditorEvent::BufferOpened { buffer });
        Ok((buffer, view))
    }

    pub fn show_buffer(&mut self, buffer: BufferId) -> Result<ViewId, &'static str> {
        if !self.buffers.contains_key(buffer) {
            return Err("buffer is stale");
        }
        let existing = self
            .views
            .iter()
            .find(|(_, view)| view.buffer == buffer)
            .map(|(view, _)| view);
        let view = existing.unwrap_or_else(|| {
            self.views
                .insert(self.buffers[buffer].restored_view(buffer))
        });
        if let Err(error) = self.show_view(view) {
            if existing.is_none() {
                self.remove_view(view)?;
            }
            return Err(error);
        }
        Ok(view)
    }

    /// Show the buffer `offset` places from the active one in `order`, the buffer line's order.
    /// Buffers missing from `order` follow it.
    pub fn cycle_buffer(
        &mut self,
        order: &[BufferId],
        offset: isize,
        wrap: bool,
    ) -> Result<ViewId, &'static str> {
        let buffers = order
            .iter()
            .copied()
            .filter(|buffer| self.buffers.contains_key(*buffer))
            .chain(self.buffers.keys().filter(|buffer| !order.contains(buffer)))
            .filter(|buffer| Some(*buffer) != self.kept_buffer)
            .collect::<Vec<_>>();
        if buffers.is_empty() {
            return Err("no buffers are open");
        }
        let current = self.active_buffer_id().unwrap_or(buffers[0]);
        let index = buffers
            .iter()
            .position(|buffer| *buffer == current)
            .unwrap_or(0);
        let target = buffers[crate::windows::offset_index(index, buffers.len(), offset, wrap)];
        self.show_buffer(target)
    }

    pub fn replace_buffer_from_disk(
        &mut self,
        buffer: BufferId,
        text: TextBuffer,
        path: PathBuf,
    ) -> bool {
        let replacement = self.file_buffer(text.clone(), path);
        let Some(target) = self.buffers.get_mut(buffer) else {
            return false;
        };
        let old = &target.text;
        let delta = text
            .reload_delta(old)
            .unwrap_or_else(|| old.disk_delta(&text.to_string()));
        let text = &replacement.text;
        let map = |position: ByteOffset| {
            let position = position.min(ByteOffset(old.len_bytes()));
            // Keep offsets in matching text. Inside replaced text, keep the relative line and
            // column where possible instead of jumping to the end of the entire replacement.
            let mut mapped = if let Some(span) = delta
                .spans()
                .iter()
                .find(|span| span.old.start <= position && position < span.old.end)
            {
                let start = delta.map_offset(span.old.start, Affinity::Before);
                let end = ByteOffset(start.get() + span.inserted_len);
                let old_line = old.byte_to_line(position).unwrap_or(0);
                let old_first = old.byte_to_line(span.old.start).unwrap_or(0);
                let old_start = old
                    .line_to_byte(old_line)
                    .unwrap_or_default()
                    .max(span.old.start);
                let first = text.byte_to_line(start).unwrap_or(0);
                let last = text.byte_to_line(end).unwrap_or(first);
                let line = (first + old_line.saturating_sub(old_first)).min(last);
                let line_start = text.line_to_byte(line).unwrap_or(start).max(start);
                let line_end = text
                    .line_to_byte(line + 1)
                    .map_or(end, |next| ByteOffset(next.get().saturating_sub(1)))
                    .min(end);
                ByteOffset(
                    (line_start.get() + position.get().saturating_sub(old_start.get()))
                        .min(line_end.get()),
                )
            } else {
                delta.map_offset(position, Affinity::After)
            };
            while !text.is_char_boundary(mapped) {
                mapped = ByteOffset(mapped.get().saturating_sub(1));
            }
            mapped
        };
        let source = old.source_version();
        for (id, view) in self
            .views
            .iter_mut()
            .filter(|(_, view)| view.buffer == buffer)
        {
            view.cursor = map(view.cursor);
            if let Some(selection) = &mut view.selection {
                selection.anchor = map(selection.anchor);
                selection.head = map(selection.head);
            }
            let scroll = old.line_to_byte(view.scroll_line).unwrap_or_default();
            let new_scroll = text.byte_to_line(map(scroll)).unwrap_or(0);
            if old.line(view.scroll_line).ok() != text.line(new_scroll).ok() {
                view.scroll_wrap_row = 0;
            }
            view.scroll_line = new_scroll;
            let marks = if view.mode == EditorMode::Multi {
                std::mem::take(&mut view.multi_marks)
            } else {
                Vec::new()
            };
            let whole_word = view.multi_whole_word;
            // The pending multi-insert belongs to the old text instance.
            if view.is_multi_insert(id, &source) || !view.block_insert.is_empty() {
                view.mode = EditorMode::Normal;
                view.selection = None;
            }
            view.clear_editing_state();
            if view.mode == EditorMode::Multi {
                view.multi_marks = marks
                    .into_iter()
                    .map(|range| ByteRange {
                        start: map(range.start),
                        end: map(range.end),
                    })
                    .collect();
                view.multi_whole_word = whole_word;
            }
        }
        let read_only = target.read_only;
        let origin = target.origin.clone();
        *target = replacement;
        self.events.push(EditorEvent::BufferReloaded { buffer });
        target.read_only = read_only;
        target.origin = origin;
        self.mark_window_changed();
        true
    }

    #[must_use]
    pub fn active_buffer_id(&self) -> Option<BufferId> {
        self.active_view()
            .and_then(|view| self.views.get(view))
            .map(|view| view.buffer)
    }
}

/// Exact editor publication source, separate from presentation-only revisions.
#[derive(Clone, Debug)]
pub struct EditorVersion {
    window: EditorWindowVersion,
    snapshot: std::sync::Arc<()>,
}
impl PartialEq for EditorVersion {
    fn eq(&self, other: &Self) -> bool {
        self.window == other.window && std::sync::Arc::ptr_eq(&self.snapshot, &other.snapshot)
    }
}
impl Eq for EditorVersion {}

impl EditorState {
    pub fn version(&self) -> EditorVersion {
        EditorVersion {
            window: self.window_version(),
            snapshot: self.editor_snapshot.clone(),
        }
    }
}
impl EditorVersion {
    pub fn window(&self) -> &EditorWindowVersion {
        &self.window
    }
}
