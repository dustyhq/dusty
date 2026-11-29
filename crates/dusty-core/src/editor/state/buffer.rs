//! Buffer text, metadata and revision identity.

use crate::editor::text::BufferRevision;
use crate::editor::text::ByteOffset;
use crate::editor::text::FileFormat;
use crate::editor::text::TextBuffer;
use crate::editor::transaction::UndoTree;
use std::path::PathBuf;

use crate::editor::state::view::View;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BufferOrigin {
    FileOrScratch,
    VirtualReadOnly {
        owner: String,
        load_id: u64,
        document: u64,
        revision: u64,
    },
}

#[derive(Clone, Debug)]
pub struct Buffer {
    pub text: TextBuffer,
    pub decorations: crate::editor::decorations::Decorations,
    changes: std::collections::VecDeque<std::sync::Arc<crate::editor::BufferChange>>,
    pub path: Option<PathBuf>,
    pub read_only: bool,
    /// An empty anchor for a media tab, not a text document.
    pub media: bool,
    pub origin: BufferOrigin,
    pub virtual_title: Option<String>,
    pub virtual_language: Option<String>,
    pub dirty: bool,
    pub saved_revision: BufferRevision,
    saved_text: Option<std::sync::Arc<str>>,
    saved_format: FileFormat,
    pub saved_view: Option<View>,
    persisted_bytes: std::sync::Arc<[u8]>,
    persisted_recovery_base: std::sync::Arc<std::sync::OnceLock<crate::files::RecoveryBase>>,
    /// A recovered original with no verified saved state. Keep its journal's base until
    /// an explicit write or reload establishes a new one.
    pub recovery_conflict: Option<crate::files::RecoveryBase>,
    pub new_file: bool,
    pub undo: UndoTree,
    /// Tree-sitter text objects from the parse of `revision`, set by the syntax session.
    pub syntax_objects: Option<(
        BufferRevision,
        std::sync::Arc<Vec<crate::editor::SyntaxObject>>,
    )>,
    /// Where Insert mode last stopped, for `gi`; it follows later edits.
    pub last_insert: Option<ByteOffset>,
    /// The last Visual selection and its kind, for `gv`; it follows later edits.
    pub last_visual: Option<crate::editor::state::view::Selection>,
}

impl Buffer {
    /// The owner of a virtual document, shown where a file would show its name.
    #[must_use]
    pub fn virtual_owner(&self) -> Option<&str> {
        match &self.origin {
            BufferOrigin::VirtualReadOnly { owner, .. } => Some(owner),
            BufferOrigin::FileOrScratch => None,
        }
    }

    /// The title of a virtual document, falling back to its owner.
    #[must_use]
    pub fn virtual_title(&self) -> Option<&str> {
        self.virtual_title
            .as_deref()
            .or_else(|| self.virtual_owner())
    }

    /// The tree-sitter text objects, when the last parse matches the current text.
    #[must_use]
    pub fn current_syntax_objects(&self) -> &[crate::editor::SyntaxObject] {
        self.syntax_objects
            .as_ref()
            .filter(|(revision, _)| *revision == self.text.revision())
            .map_or(&[], |(_, objects)| objects.as_slice())
    }

    #[must_use]
    pub fn new(mut text: TextBuffer, path: Option<PathBuf>) -> Self {
        let saved_revision = text.revision();
        let (saved_text, persisted_bytes, undo) = match text.take_disk_snapshot() {
            Some(disk) => (disk.text, disk.bytes, disk.undo.unwrap_or_default()),
            None => (
                text.to_string().into(),
                text.to_bytes().into(),
                UndoTree::default(),
            ),
        };
        let persisted_recovery_base = text.take_read_recovery_base();
        Self {
            undo,
            decorations: crate::editor::decorations::Decorations::default(),
            changes: std::collections::VecDeque::new(),
            saved_format: text.format().clone(),
            text,
            path,
            read_only: false,
            media: false,
            origin: BufferOrigin::FileOrScratch,
            virtual_title: None,
            virtual_language: None,
            dirty: false,
            saved_revision,
            saved_text: Some(saved_text),
            saved_view: None,
            persisted_bytes,
            persisted_recovery_base: std::sync::Arc::new(
                persisted_recovery_base
                    .map_or_else(std::sync::OnceLock::new, std::sync::OnceLock::from),
            ),
            recovery_conflict: None,
            new_file: false,
            syntax_objects: None,
            last_insert: None,
            last_visual: None,
        }
    }

    /// An unnamed, clean, empty scratch that was never edited, so nothing is lost by
    /// reusing or removing it. One that was typed in and undone keeps its redo history.
    #[must_use]
    pub fn is_untouched_scratch(&self) -> bool {
        self.path.is_none()
            && !self.dirty
            && self.text.len_bytes() == 0
            && self.undo.is_empty()
            && self.origin == BufferOrigin::FileOrScratch
    }

    #[must_use]
    pub fn is_virtual_read_only(&self) -> bool {
        matches!(self.origin, BufferOrigin::VirtualReadOnly { .. })
    }

    pub fn record_change(
        &mut self,
        edits: crate::editor::text::TextEditSet,
        delta: crate::editor::text::EditDelta,
    ) -> std::sync::Arc<crate::editor::BufferChange> {
        let change = std::sync::Arc::new(crate::editor::BufferChange {
            before: edits.base_revision(),
            after: self.text.revision(),
            edits,
            delta,
        });
        self.changes.push_back(change.clone());
        if self.changes.len() > 64 {
            self.changes.pop_front();
        }
        change
    }

    /// Changes are contiguous within this buffer instance; a gap needs a snapshot.
    pub fn changes_since(
        &self,
        revision: BufferRevision,
    ) -> Option<Vec<std::sync::Arc<crate::editor::BufferChange>>> {
        if revision == self.text.revision() {
            return Some(Vec::new());
        }
        let start = self
            .changes
            .iter()
            .position(|change| change.before == revision)?;
        Some(self.changes.iter().skip(start).cloned().collect())
    }

    pub fn refresh_dirty(&mut self) {
        self.dirty = self
            .saved_text
            .as_ref()
            .is_none_or(|saved| !self.text.text_equals(saved))
            || self.text.format().utf8_bom != self.saved_format.utf8_bom
            || self.text.format().line_endings != self.saved_format.line_endings;
    }

    pub fn restored_view(&self, buffer: crate::editor::state::BufferId) -> View {
        let mut view = self.saved_view.clone().unwrap_or_else(|| View::new(buffer));
        view.cursor = view.cursor.min(ByteOffset(self.text.len_bytes()));
        while !self.text.is_char_boundary(view.cursor) {
            view.cursor = ByteOffset(view.cursor.get().saturating_sub(1));
        }
        view.scroll_line = view
            .scroll_line
            .min(self.text.len_lines().saturating_sub(1));
        view
    }

    pub fn set_saved_snapshot(&mut self, snapshot: Option<(std::sync::Arc<str>, FileFormat)>) {
        self.saved_text = snapshot.map(|(text, format)| {
            self.saved_format = format;
            text
        });
        self.refresh_dirty();
    }

    pub fn mark_saved(&mut self, revision: BufferRevision) {
        if revision == self.text.revision() {
            self.mark_saved_as(revision, self.text.to_bytes(), self.path.clone());
        }
    }

    pub fn mark_saved_as(
        &mut self,
        revision: BufferRevision,
        bytes: Vec<u8>,
        path: Option<PathBuf>,
    ) {
        if let Ok(saved) = TextBuffer::from_bytes(&bytes) {
            self.saved_text = Some(saved.to_string().into());
            self.saved_format = saved.format().clone();
        }
        self.publish_saved_bytes(revision, bytes.into(), path);
        self.refresh_dirty();
    }

    pub(in crate::editor) fn publish_saved_bytes(
        &mut self,
        revision: BufferRevision,
        bytes: std::sync::Arc<[u8]>,
        path: Option<PathBuf>,
    ) {
        self.path = path;
        self.saved_revision = revision;
        self.persisted_bytes = bytes;
        self.persisted_recovery_base = std::sync::Arc::default();
        self.recovery_conflict = None;
        self.new_file = false;
    }

    pub(in crate::editor) fn publish_saved_snapshot(
        &mut self,
        text: std::sync::Arc<str>,
        format: FileFormat,
        known_clean: bool,
    ) {
        self.saved_text = Some(text);
        self.saved_format = format;
        if known_clean {
            self.dirty = false;
        } else {
            self.refresh_dirty();
        }
    }

    /// Pick up the history saved with this file, when the file still holds the saved text.
    pub fn restore_undo_history(&mut self, directory: &std::path::Path, maximum_bytes: usize) {
        if let Some(path) = &self.path
            && let Some(tree) = crate::editor::transaction::load_undo_history(
                directory,
                path,
                &self.text,
                maximum_bytes,
            )
        {
            self.undo = tree;
        }
    }

    /// Attach the worker's fingerprint of the newly saved bytes.
    pub fn cache_persisted_recovery_base(&self, base: crate::files::RecoveryBase) {
        let _ = self.persisted_recovery_base.set(base);
    }

    /// Return the journal base or its cache, without hashing on the editor thread.
    #[must_use]
    pub fn recovery_base(&self) -> crate::files::RecoveryBaseSource {
        use crate::files::RecoveryBase;
        use crate::files::RecoveryBaseSource;
        if self.path.is_none() {
            RecoveryBaseSource::Known(RecoveryBase::Unknown)
        } else if let Some(base) = self.recovery_conflict {
            RecoveryBaseSource::Known(base)
        } else if self.new_file {
            RecoveryBaseSource::Known(RecoveryBase::Missing)
        } else {
            RecoveryBaseSource::Persisted(self.persisted_recovery_base.clone())
        }
    }

    /// Share the exact saved bytes with the recovery worker without copying them.
    #[must_use]
    pub fn persisted_bytes_snapshot(&self) -> std::sync::Arc<[u8]> {
        self.persisted_bytes.clone()
    }

    #[must_use]
    pub fn persisted_bytes(&self) -> &[u8] {
        &self.persisted_bytes
    }
}
