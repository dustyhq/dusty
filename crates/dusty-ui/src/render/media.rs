//! Render the shared media tab and picker thumbnail projection.

use std::sync::Arc;

use crate::config::Config;
use crate::graphics::{GraphicsSupport, ImageId, Placement, Rect, paint_cells};
use crate::{Frame, Style};

#[derive(Clone, Debug, Default)]
pub struct MediaPane {
    pub picture: Option<Arc<Placement>>,
    pub support: GraphicsSupport,
    pub info: String,
    pub details: Vec<String>,
    pub waveform: Option<Arc<[u8]>>,
    pub progress: u8,
    /// With a label (the volume), the status row gets a seek bar that fills the room
    /// between `info` and the label, which goes at the right.
    pub transport: Option<String>,
    pub hint: Option<&'static str>,
}

impl PartialEq for MediaPane {
    fn eq(&self, other: &Self) -> bool {
        let picture = |picture: &Placement| (picture.id, picture.generation);
        self.picture.as_deref().map(picture) == other.picture.as_deref().map(picture)
            && self.support == other.support
            && self.info == other.info
            && self.details == other.details
            && self.waveform == other.waveform
            && self.progress == other.progress
            && self.transport == other.transport
            && self.hint == other.hint
    }
}

impl Eq for MediaPane {}

/// Leave room for the status, metadata and waveform before fitting the picture.
pub fn picture_area(mut rect: Rect, details: usize, waveform: bool) -> Rect {
    let reserved = 1 + details.min(3) as u16 + if waveform { 4 } else { 0 };
    rect.height = rect.height.saturating_sub(reserved);
    rect
}

/// Draw the pane and return where a focused pane's cursor rests: on the first cell of its
/// info row, the play or pause button of a video or sound and the name of a picture.
pub(super) fn render(
    frame: &mut Frame,
    rect: Rect,
    pane: &MediaPane,
    config: &Config,
) -> Option<(u16, u16)> {
    let right = rect.x.saturating_add(rect.width).min(frame.grid.width());
    let bottom = rect.y.saturating_add(rect.height).min(frame.grid.height());
    if right <= rect.x || bottom <= rect.y {
        return None;
    }
    for y in rect.y..bottom {
        for x in rect.x..right {
            frame.grid.set_cell(x, y, " ", Style::Default);
        }
    }
    let area = picture_area(rect, pane.details.len(), pane.waveform.is_some());
    if let Some(picture) = &pane.picture
        && area.width > 0
        && area.height > 0
    {
        let mut picture = (**picture).clone();
        let (cw, ch) = pane.support.cell_px;
        let pw = f64::from(picture.picture.width);
        let ph = f64::from(picture.picture.height);
        let scale = (f64::from(area.width) * f64::from(cw) / pw)
            .min(f64::from(area.height) * f64::from(ch) / ph);
        let width = ((pw * scale / f64::from(cw)).round() as u16).clamp(1, area.width);
        let height = ((ph * scale / f64::from(ch)).round() as u16).clamp(1, area.height);
        let cells = Rect {
            x: area.x + (area.width - width) / 2,
            y: area.y + (area.height - height) / 2,
            width,
            height,
        };
        // Native images need their prepared physical size. Keep the old pixels on resize;
        // blocks can fill the new area immediately, even while a native image is prepared.
        let native = picture.cells.width == width && picture.cells.height == height;
        picture.cells = cells;
        if !native {
            picture.encoded = None;
        }
        if paint_cells(
            &mut frame.grid,
            cells,
            &picture,
            pane.support,
            config.media.blocks,
        ) {
            // One content can be visible in more than one split. Use native graphics once;
            // the other split still has a picture, painted in blocks.
            if frame.graphics.iter().any(|placed| placed.id == picture.id) {
                picture.encoded = None;
                let _ = paint_cells(
                    &mut frame.grid,
                    cells,
                    &picture,
                    pane.support,
                    config.media.blocks,
                );
            } else {
                frame.graphics.push(picture);
            }
        }
    }
    let mut y = (area.y + area.height).min(bottom - 1);
    for detail in &pane.details {
        if y >= bottom - 1 {
            break;
        }
        frame
            .grid
            .put_text_clipped(rect.x, y, detail, Style::Default, right);
        y += 1;
    }
    if let Some(peaks) = pane.waveform.as_deref().filter(|peaks| !peaks.is_empty()) {
        let rows = (bottom - 1 - y).min(4);
        let width = usize::from(right - rect.x);
        for column in 0..width {
            let start = column * peaks.len() / width;
            let end = ((column + 1) * peaks.len() / width).max(start + 1);
            let peak = peaks[start..end].iter().copied().max().unwrap_or(0);
            let style = if column * 100 < width * usize::from(pane.progress) {
                Style::Accent
            } else {
                Style::Muted
            };
            let level = u16::from(peak) * rows * 8 / 100;
            for row in 0..rows {
                let part = level.saturating_sub(row * 8).min(8);
                let glyph = [" ", "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"][usize::from(part)];
                frame
                    .grid
                    .set_cell(rect.x + column as u16, y + rows - row - 1, glyph, style);
            }
        }
    }
    let status = bottom - 1;
    for x in rect.x..right {
        frame.grid.set_cell(x, status, " ", Style::Status);
    }
    // A hint on the status row takes its right end; the seek bar stops before it.
    let hint_x = pane.hint.filter(|_| pane.picture.is_some()).map(|hint| {
        right
            .saturating_sub(hint.chars().count() as u16)
            .max(rect.x)
    });
    let end = hint_x.map_or(right, |x| x.saturating_sub(1).max(rect.x));
    let info_end = frame
        .grid
        .put_text_clipped(rect.x, status, &pane.info, Style::Status, end);
    if let Some(label) = &pane.transport {
        seek_bar(frame, info_end, status, end, label, pane.progress);
    }
    if let Some(hint) = pane.hint {
        let (row, style) = if pane.picture.is_some() {
            (status, Style::Status)
        } else {
            (rect.y, Style::Muted)
        };
        let x = if row == status {
            right
                .saturating_sub(hint.chars().count() as u16)
                .max(rect.x)
        } else {
            rect.x
        };
        frame.grid.put_text_clipped(x, row, hint, style, right);
    }
    Some((rect.x, status))
}

/// Draw `label` ending at `end` and a bar from `start` up to it, one cell of space on
/// each side, filled to `progress` percent. Too narrow for a bar, only the label.
fn seek_bar(frame: &mut Frame, start: u16, y: u16, end: u16, label: &str, progress: u8) {
    let label_width = u16::try_from(frame.grid.display_width(label)).unwrap_or(u16::MAX);
    let label_x = end.saturating_sub(label_width);
    if label_x <= start {
        return;
    }
    frame
        .grid
        .put_text_clipped(label_x, y, label, Style::Status, end);
    let (from, to) = (start.saturating_add(1), label_x.saturating_sub(1));
    if to < from.saturating_add(4) {
        return;
    }
    // Box-drawing lines are two cells wide where ambiguous characters are wide.
    let (done, rest) = if frame.grid.display_width("━") == 1 && frame.grid.display_width("─") == 1
    {
        ("━", "─")
    } else {
        ("=", "-")
    };
    let filled = usize::from(to - from) * usize::from(progress.min(100)) / 100;
    for (i, x) in (from..to).enumerate() {
        let glyph = if i < filled { done } else { rest };
        frame.grid.set_cell(x, y, glyph, Style::Status);
    }
}

/// Assign a fresh image id; 31 is reserved for the startup query.
pub fn image_id() -> ImageId {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(32);
    loop {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        if id >= 32
            && let Some(id) = ImageId::new(id)
        {
            return id;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status_row(width: u16, pane: &MediaPane) -> String {
        let mut frame = Frame {
            graphics: Vec::new(),
            grid: crate::CellGrid::new(width, 3),
            cursor: None,
        };
        let rect = Rect {
            x: 0,
            y: 0,
            width,
            height: 3,
        };
        let cursor = render(&mut frame, rect, pane, &Config::default());
        // The cursor rests on the row's first cell: the play or pause button.
        assert_eq!(cursor, Some((0, 2)));
        frame.grid.row_text(2)
    }

    #[test]
    fn seek_bar_fills_the_status_row_between_the_times_and_the_volume() {
        let pane = MediaPane {
            info: "▶ 0:02 / 0:04".into(),
            transport: Some("vol 100%".into()),
            progress: 50,
            ..MediaPane::default()
        };
        for width in [40, 120] {
            let row = status_row(width, &pane);
            assert_eq!(row.chars().count(), usize::from(width), "{row}");
            assert!(row.starts_with("▶ 0:02 / 0:04 ━"), "{row}");
            assert!(row.ends_with("─ vol 100%"), "{row}");
            let bar = usize::from(width) - "▶ 0:02 / 0:04".chars().count() - " vol 100%".len() - 1;
            assert_eq!(row.matches('━').count(), bar / 2, "{row}");
            assert_eq!(row.matches('─').count(), bar - bar / 2, "{row}");
        }
        // Too narrow for a bar: the times and the volume, nothing drawn over them.
        assert_eq!(status_row(24, &pane), "▶ 0:02 / 0:04   vol 100%");
    }
}
