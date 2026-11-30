use super::{BlocksMode, Picture, Rect, cells};
use crate::{CellGrid, PtyColor, PtyStyle, Style};

const QUADRANTS: [char; 16] = [
    ' ', '▘', '▝', '▀', '▖', '▌', '▞', '▛', '▗', '▚', '▐', '▜', '▄', '▙', '▟', '█',
];

pub(super) fn paint(grid: &mut CellGrid, rect: Rect, picture: &Picture, mode: BlocksMode) {
    if !picture.valid() || rect.width == 0 || rect.height == 0 {
        return;
    }
    let (width, height) = match mode {
        BlocksMode::Half => (1, 2),
        BlocksMode::Quadrant => (2, 2),
        BlocksMode::Sextant => (2, 3),
    };
    let bounds = Rect {
        width: rect.width.min(grid.width().saturating_sub(rect.x)),
        height: rect.height.min(grid.height().saturating_sub(rect.y)),
        ..rect
    };
    for (x, y) in cells(bounds) {
        let mut samples = [[0; 3]; 6];
        for row in 0..height {
            let dy = u64::from(y - rect.y) * height + row;
            let sy =
                (2 * dy + 1) * u64::from(picture.height) / (2 * u64::from(rect.height) * height);
            for col in 0..width {
                let dx = u64::from(x - rect.x) * width + col;
                let sx =
                    (2 * dx + 1) * u64::from(picture.width) / (2 * u64::from(rect.width) * width);
                let offset = ((sy * u64::from(picture.width) + sx) * 4) as usize;
                let pixel = &picture.rgba[offset..offset + 4];
                let alpha = u16::from(pixel[3]);
                samples[(row * width + col) as usize] =
                    [pixel[0], pixel[1], pixel[2]].map(|c| (u16::from(c) * alpha / 255) as u8);
            }
        }
        let (glyph, top, bottom) = match mode {
            BlocksMode::Half => ('▀', samples[0], samples[1]),
            BlocksMode::Quadrant => {
                let (mask, fg, bg) = split(&samples[..4]);
                (QUADRANTS[mask as usize], fg, bg)
            }
            BlocksMode::Sextant => {
                let (mask, fg, bg) = split(&samples);
                (sextant(mask), fg, bg)
            }
        };
        let rgb = |[r, g, b]: [u8; 3]| Some(PtyColor::Rgb(r, g, b));
        let style = Style::Terminal(PtyStyle {
            foreground: rgb(top),
            background: rgb(bottom),
            ..PtyStyle::default()
        });
        grid.set_cell_with_width(x, y, glyph.encode_utf8(&mut [0; 4]), style, 1);
    }
}

// Try each split of the luminance-sorted samples, keeping the two means with the least
// squared RGB error. Starting at the median makes ties stable.
fn split(samples: &[[u8; 3]]) -> (u32, [u8; 3], [u8; 3]) {
    let mut indices = [0, 1, 2, 3, 4, 5];
    let order = &mut indices[..samples.len()];
    order.sort_by_key(|&i| {
        let [r, g, b] = samples[i].map(u32::from);
        2126 * r + 7152 * g + 722 * b
    });
    let mut best = (u32::MAX, 0, [0; 3], [0; 3]);
    let median = samples.len() / 2;
    for i in (median..samples.len()).chain(1..median) {
        let (dark, light) = order.split_at(i);
        let (bg_error, bg) = group(samples, dark);
        let (fg_error, fg) = group(samples, light);
        if bg_error + fg_error < best.0 {
            let mask = light.iter().fold(0, |mask, index| mask | (1 << index));
            best = (bg_error + fg_error, mask, fg, bg);
        }
    }
    (best.1, best.2, best.3)
}

fn group(samples: &[[u8; 3]], group: &[usize]) -> (u32, [u8; 3]) {
    let mut sum = [0u32; 3];
    for &index in group {
        for (total, sample) in sum.iter_mut().zip(samples[index]) {
            *total += u32::from(sample);
        }
    }
    let n = group.len() as u32;
    let mean = sum.map(|total| ((total + n / 2) / n) as u8);
    let error = group.iter().fold(0, |error, &index| {
        error
            + samples[index]
                .into_iter()
                .zip(mean)
                .map(|(a, b)| u32::from(a.abs_diff(b)).pow(2))
                .sum::<u32>()
    });
    (error, mean)
}

fn sextant(mask: u32) -> char {
    match mask {
        0 => ' ',
        21 => '▌',
        42 => '▐',
        63 => '█',
        // Unicode omits the empty, full, and two half-blocks, which already exist.
        _ => char::from_u32(0x1fb00 + mask - 1 - u32::from(mask > 21) - u32::from(mask > 42))
            .expect("valid sextant mask"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paints_half_quadrant_and_sextant_cells_from_a_4_by_4_picture() {
        let rgba: Vec<u8> = (0..16)
            .flat_map(|i| {
                [255 * u8::from(i < 8 || i % 4 == 3); 3]
                    .into_iter()
                    .chain([255])
            })
            .collect();
        let picture = Picture {
            width: 4,
            height: 4,
            rgba: rgba.into(),
        };
        let rect = Rect {
            x: 0,
            y: 0,
            width: 2,
            height: 2,
        };
        let mut grid = CellGrid::new(2, 2);
        paint(&mut grid, rect, &picture, BlocksMode::Half);
        assert_eq!(grid.row_text(0), "▀▀");
        let Style::Terminal(white) = grid.get(1, 1).unwrap().style else {
            panic!("missing block style")
        };
        assert_eq!(white.foreground, Some(PtyColor::Rgb(255, 255, 255)));
        assert_eq!(white.background, white.foreground);
        paint(&mut grid, rect, &picture, BlocksMode::Quadrant);
        assert_eq!(grid.row_text(1), "▄▐");
        paint(&mut grid, rect, &picture, BlocksMode::Sextant);
        assert_eq!(grid.row_text(1), "\u{1fb35}▐");
        assert_eq!(sextant(1), '\u{1fb00}');
        assert_eq!(sextant(62), '\u{1fb3b}');
    }
}
