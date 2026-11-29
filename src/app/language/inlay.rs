//! Anchored positions for the language server's inlay text and color previews.

use crate::app::App;
use crate::editor::BufferId;
use crate::editor::decorations::{Gravity, MarkId};
use crate::editor::text::{ByteOffset, ByteRange, TextVersion};
use std::collections::{BTreeMap, BTreeSet};

type InlayKey = (u64, ByteOffset, String);
type ColorKey = (String, u64, ByteOffset, ByteOffset, (u8, u8, u8));

#[derive(Default)]
pub(super) struct LanguageMarks {
    versions: BTreeMap<BufferId, TextVersion>,
    dirty: BTreeSet<BufferId>,
    inlays: BTreeMap<BufferId, BTreeMap<InlayKey, MarkId>>,
    colors: BTreeMap<BufferId, BTreeMap<ColorKey, MarkId>>,
}

impl App {
    pub(super) fn language_marks_changed(&mut self, id: BufferId) {
        self.language.marks.dirty.insert(id);
    }

    pub(super) fn clear_lsp_inlay_hints(&mut self) {
        if !self.ui.lsp_inlay_hints.is_empty() {
            self.language
                .marks
                .dirty
                .extend(self.ui.lsp_inlay_hints.iter().map(|hint| hint.buffer));
            self.ui.lsp_inlay_hints.clear();
        }
    }

    pub(in crate::app) fn project_language_marks(&mut self) {
        let marks = &mut self.language.marks;
        marks
            .dirty
            .extend(marks.versions.iter().filter_map(|(&id, version)| {
                (!self
                    .state
                    .buffers
                    .get(id)
                    .is_some_and(|buffer| &buffer.text.source_version() == version))
                .then_some(id)
            }));
        if marks.dirty.is_empty() {
            return;
        }
        let dirty = std::mem::take(&mut marks.dirty);
        let mut old_inlays = BTreeMap::new();
        let mut old_colors = BTreeMap::new();
        for &id in &dirty {
            marks.versions.remove(&id);
            if let Some(previous) = marks.inlays.remove(&id) {
                old_inlays.insert(id, previous);
            }
            if let Some(previous) = marks.colors.remove(&id) {
                old_colors.insert(id, previous);
            }
        }
        self.ui.lsp_inlay_hints.retain_mut(|hint| {
            if !dirty.contains(&hint.buffer) {
                return true;
            }
            let Some(buffer) = self.state.buffers.get(hint.buffer) else {
                return false;
            };
            let key = (hint.revision.0, hint.position, hint.label.clone());
            let mark = if let Some(mark) = old_inlays
                .get_mut(&hint.buffer)
                .and_then(|old| old.remove(&key))
            {
                mark
            } else {
                let Some(position) = buffer.text.map_offset_since(hint.revision, hint.position)
                else {
                    return false;
                };
                let buffer = &mut self.state.buffers[hint.buffer];
                let Some(mark) = buffer.decorations.insert(
                    &buffer.text,
                    "inlay",
                    ByteRange::empty(position),
                    Gravity::Right,
                    Gravity::Right,
                ) else {
                    return false;
                };
                mark
            };
            let buffer = &self.state.buffers[hint.buffer];
            let Some(range) = buffer.decorations.range(mark) else {
                return false;
            };
            hint.position = range.start;
            hint.revision = buffer.text.revision();
            marks
                .versions
                .entry(hint.buffer)
                .or_insert_with(|| buffer.text.source_version());
            if let Some(replaced) = marks
                .inlays
                .entry(hint.buffer)
                .or_default()
                .insert((hint.revision.0, hint.position, hint.label.clone()), mark)
            {
                self.state.buffers[hint.buffer].decorations.remove(replaced);
            }
            true
        });
        self.ui.lsp_colors.retain_mut(|span| {
            if !dirty.contains(&span.buffer) {
                return true;
            }
            let Some(buffer) = self.state.buffers.get(span.buffer) else {
                return false;
            };
            let key = (
                span.server.clone(),
                span.revision.0,
                span.range.start,
                span.range.end,
                span.rgb,
            );
            let mark = if let Some(mark) = old_colors
                .get_mut(&span.buffer)
                .and_then(|old| old.remove(&key))
            {
                mark
            } else {
                let Some(range) = buffer.text.map_range_since(span.revision, span.range) else {
                    return false;
                };
                let buffer = &mut self.state.buffers[span.buffer];
                let Some(mark) = buffer.decorations.insert(
                    &buffer.text,
                    "color",
                    range,
                    Gravity::Right,
                    Gravity::Left,
                ) else {
                    return false;
                };
                mark
            };
            let buffer = &self.state.buffers[span.buffer];
            let Some(range) = buffer.decorations.range(mark) else {
                return false;
            };
            span.range = range;
            span.revision = buffer.text.revision();
            marks
                .versions
                .entry(span.buffer)
                .or_insert_with(|| buffer.text.source_version());
            if let Some(replaced) = marks.colors.entry(span.buffer).or_default().insert(
                (
                    span.server.clone(),
                    span.revision.0,
                    span.range.start,
                    span.range.end,
                    span.rgb,
                ),
                mark,
            ) {
                self.state.buffers[span.buffer].decorations.remove(replaced);
            }
            true
        });
        let obsolete = old_inlays
            .into_iter()
            .flat_map(|(id, previous)| previous.into_values().map(move |mark| (id, mark)))
            .chain(
                old_colors
                    .into_iter()
                    .flat_map(|(id, previous)| previous.into_values().map(move |mark| (id, mark))),
            );
        for (id, mark) in obsolete {
            if let Some(buffer) = self.state.buffers.get_mut(id) {
                buffer.decorations.remove(mark);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::editor::text::{ByteOffset, ByteRange, TextBuffer, TextEdit, TextEditSet};
    use crate::editor::{EditorOperation, EditorTransaction, TransactionId};

    #[test]
    fn inlays_and_colors_survive_more_than_the_text_mapping_history() {
        let (_dirs, mut app) = crate::app::tests::app();
        let (id, _) = app
            .state
            .open_text(TextBuffer::from_text("#fff"), None)
            .unwrap();
        let revision = app.state.buffers[id].text.revision();
        app.ui.lsp_inlay_hints.push(crate::ui::UiInlayHint {
            buffer: id,
            revision,
            position: ByteOffset(4),
            label: "color".into(),
        });
        app.ui.lsp_colors.push(crate::ui::UiColorSpan {
            server: "test".into(),
            buffer: id,
            revision,
            range: ByteRange::new(ByteOffset(0), ByteOffset(4)).unwrap(),
            rgb: (255, 255, 255),
        });
        app.language_marks_changed(id);
        app.project_language_marks();
        let idle = (app.state.revision, app.ui.revision);
        app.project_language_marks();
        assert_eq!((app.state.revision, app.ui.revision), idle);
        for _ in 0..70 {
            let revision = app.state.buffers[id].text.revision();
            app.state
                .apply_transaction(&EditorTransaction::new(TransactionId(1)).with_operation(
                    EditorOperation::ApplyEdits {
                        buffer: id,
                        edits: TextEditSet::new(
                            revision,
                            vec![TextEdit::new(ByteRange::empty(ByteOffset(0)), "x")],
                        ),
                    },
                ))
                .unwrap();
        }
        app.project_language_marks();
        assert_eq!(app.ui.lsp_inlay_hints[0].position, ByteOffset(74));
        assert_eq!(
            app.ui.lsp_colors[0].range,
            ByteRange::new(ByteOffset(70), ByteOffset(74)).unwrap()
        );
        app.state
            .apply_transaction(
                &EditorTransaction::new(TransactionId(1))
                    .with_operation(EditorOperation::Undo { buffer: id }),
            )
            .unwrap();
        app.project_language_marks();
        assert_eq!(app.ui.lsp_inlay_hints[0].position, ByteOffset(73));
        assert_eq!(app.ui.lsp_colors[0].range.start, ByteOffset(69));
        app.state
            .replace_buffer_from_disk(id, TextBuffer::from_text("new"), "/file".into());
        app.project_language_marks();
        assert!(app.ui.lsp_inlay_hints.is_empty());
        assert!(app.ui.lsp_colors.is_empty());
    }
}
