//! Display a generated gradient for three seconds to check a terminal's graphics support.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use dusty_ui::config::load_bundled_config;
use dusty_ui::graphics::{EncodedPicture, ImageId, Picture, Placement, Rect, paint_cells};
use dusty_ui::{CellGrid, Frame, TerminalOptions, TerminalSession};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let bundled = load_bundled_config();
    let media = bundled.config.media;
    let mut terminal = TerminalSession::enter(
        TerminalOptions {
            color_mode: bundled.config.ui.color_mode,
            media,
            alternate_screen: true,
            bracketed_paste: false,
            focus_events: false,
            mouse: false,
        },
        bundled.theme,
    )?;
    let (columns, rows) = terminal.size()?;
    let support = terminal.graphics();
    let summary = terminal.capability_summary();
    let cells = Rect {
        x: 2,
        y: 2,
        width: 28.min(columns.saturating_sub(3)),
        height: 10.min(rows.saturating_sub(3)),
    };
    if cells.width == 0 || cells.height == 0 {
        return Ok(());
    }
    let width = u32::from(cells.width) * u32::from(support.cell_px.0);
    let height = u32::from(cells.height) * u32::from(support.cell_px.1);
    let rgba: Vec<u8> = (0..height)
        .flat_map(|y| {
            (0..width).flat_map(move |x| {
                let r = (x * 255 / width) as u8;
                let g = (y * 255 / height) as u8;
                [r, g, 255 - r, 255]
            })
        })
        .collect();
    let picture = Arc::new(Picture {
        width,
        height,
        rgba: rgba.into(),
    });
    let encoded = EncodedPicture::prepare(&picture, support)?.map(Arc::new);
    let placement = Placement {
        id: ImageId::new(42).expect("nonzero image id"),
        cells,
        picture,
        generation: 0,
        encoded,
    };
    let mut frame = Frame {
        grid: CellGrid::new(columns, rows),
        cursor: None,
        graphics: Vec::new(),
    };
    if paint_cells(&mut frame.grid, cells, &placement, support, media.blocks) {
        frame.graphics.push(placement);
    }
    terminal.draw(&frame)?;
    thread::sleep(Duration::from_secs(3));
    drop(terminal);

    // Emit the chosen mode on stderr only after restoring the display.
    eprintln!("{summary}");
    Ok(())
}
