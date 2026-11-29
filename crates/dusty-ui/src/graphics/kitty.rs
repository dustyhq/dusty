use std::io::{self, Write};

use super::{ImageId, Rect, passthrough};

const DIACRITICS: &[char] = &include!("kitty_diacritics.inc");

pub(super) fn fits_placeholders(rect: Rect) -> bool {
    usize::from(rect.width.max(rect.height)) <= DIACRITICS.len()
}

pub(super) fn placeholder(id: ImageId, row: u16, col: u16) -> String {
    let mut symbol = String::from('\u{10eeee}');
    symbol.push(DIACRITICS[usize::from(row)]);
    symbol.push(DIACRITICS[usize::from(col)]);
    if id.get() > 0xff_ffff {
        symbol.push(DIACRITICS[(id.get() >> 24) as usize]);
    }
    symbol
}

pub(super) fn command(writer: &mut impl Write, data: &str, tmux: bool) -> io::Result<()> {
    passthrough(writer, format!("\x1b_G{data}\x1b\\").as_bytes(), tmux)
}

pub(super) fn direct_data(
    writer: &mut impl Write,
    header: &str,
    base64: &str,
    tmux: bool,
) -> io::Result<()> {
    const CHUNK: usize = 4096;
    let mut chunks = base64.as_bytes().chunks(CHUNK).peekable();
    let mut prefix = header;
    while let Some(chunk) = chunks.next() {
        let more = u8::from(chunks.peek().is_some());
        let chunk = std::str::from_utf8(chunk).expect("base64 is ASCII");
        command(writer, &format!("{prefix}m={more};{chunk}"), tmux)?;
        prefix = "";
    }
    Ok(())
}

pub(super) fn virtual_placement(id: ImageId, rect: Rect) -> String {
    format!(
        "a=p,U=1,i={},c={},r={},q=2",
        id.get(),
        rect.width,
        rect.height
    )
}

pub(super) fn direct_placement(id: ImageId, rect: Rect, crop: Option<[u32; 4]>) -> String {
    let mut command = format!(
        "a=p,i={},c={},r={},C=1,z=-1,q=2",
        id.get(),
        rect.width,
        rect.height
    );
    if let Some([x, y, width, height]) = crop {
        use std::fmt::Write;
        let _ = write!(command, ",x={x},y={y},w={width},h={height}");
    }
    command
}

pub(super) fn delete(id: ImageId, free: bool) -> String {
    let how = if free { 'I' } else { 'i' };
    format!("a=d,d={how},i={},q=2", id.get())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kitty_placement_and_deletion_bytes() {
        let id = ImageId::new(0x0100_002a).unwrap();
        let rect = Rect {
            x: 1,
            y: 2,
            width: 3,
            height: 2,
        };
        let mut output = Vec::new();
        command(&mut output, &virtual_placement(id, rect), false).unwrap();
        command(&mut output, &direct_placement(id, rect, None), false).unwrap();
        command(&mut output, &delete(id, true), false).unwrap();
        assert_eq!(
            output,
            b"\x1b_Ga=p,U=1,i=16777258,c=3,r=2,q=2\x1b\\\x1b_Ga=p,i=16777258,c=3,r=2,C=1,z=-1,q=2\x1b\\\x1b_Ga=d,d=I,i=16777258,q=2\x1b\\"
        );
        assert_eq!(placeholder(id, 0, 2), "\u{10eeee}\u{0305}\u{030e}\u{030d}");
    }

    #[test]
    fn kitty_data_continuation_contains_only_the_more_flag() {
        let mut output = Vec::new();
        let data = "A".repeat(4096);
        direct_data(&mut output, "a=t,i=42,", &format!("{data}AQID"), false).unwrap();
        assert_eq!(
            output,
            format!("\x1b_Ga=t,i=42,m=1;{data}\x1b\\\x1b_Gm=0;AQID\x1b\\").as_bytes()
        );
    }
}
