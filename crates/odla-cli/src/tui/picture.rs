//! A picture of drawn lines, for the model to see the colors of what it made.

use font8x8::{UnicodeFonts, BASIC_FONTS, BOX_FONTS, GREEK_FONTS, LATIN_FONTS};
use ratatui::style::{Color, Modifier};
use ratatui::text::Line;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// The pixels of a cell, as tall as in most terminals.
const WIDE: usize = 8;
const TALL: usize = 16;
/// The longest side that models see; see `images` in odla-core.
const MAX_SIDE: usize = 2000;
/// For the terminal's own colors, which a program cannot tell: those of a dark one.
const FRONT: Rgb = [204, 204, 204];
const BACK: Rgb = [24, 24, 24];

type Rgb = [u8; 3];

/// `lines` as a PNG, `width` columns wide. Letters, lines, blocks and braille have their
/// shape; other characters are a plain mark in their color.
pub fn png(lines: &[Line], width: usize) -> Vec<u8> {
    let (width, height) = (width.max(1), lines.len().max(1));
    let row = width * WIDE;
    let mut pixels = vec![BACK; row * height * TALL];
    for (y, line) in lines.iter().enumerate() {
        let mut x = 0;
        for span in &line.spans {
            let style = line.style.patch(span.style);
            let (mut front, mut back) = (rgb(style.fg, FRONT), rgb(style.bg, BACK));
            if style.add_modifier.contains(Modifier::REVERSED) {
                (front, back) = (back, front);
            }
            if style.add_modifier.contains(Modifier::DIM) {
                front = std::array::from_fn(|i| u8::midpoint(front[i], back[i]));
            }
            for symbol in span.content.graphemes(true) {
                let cells = symbol.width();
                let shape = symbol.chars().next().map_or([0; TALL], shape);
                for cell in x..(x + cells).min(width) {
                    for (dy, bits) in shape.iter().enumerate() {
                        let at = (y * TALL + dy) * row + cell * WIDE;
                        for (dx, pixel) in pixels[at..at + WIDE].iter_mut().enumerate() {
                            *pixel = if bits >> dx & 1 == 1 { front } else { back };
                        }
                    }
                }
                x += cells;
            }
        }
    }
    // Of a very large terminal every nth pixel is enough.
    let step = row.max(height * TALL).div_ceil(MAX_SIDE);
    let (wide, tall) = (row.div_ceil(step), (height * TALL).div_ceil(step));
    let mut raw = Vec::with_capacity((wide * 3 + 1) * tall);
    for line in pixels.chunks(row).step_by(step) {
        raw.push(0);
        raw.extend(line.iter().step_by(step).flatten());
    }
    encode(wide, tall, &raw)
}

/// Each row of a character's pixels, with the leftmost in the lowest bit.
fn shape(c: char) -> [u8; TALL] {
    let code = c as usize;
    // The lower `n` rows, and the left `n` columns.
    let lower = |n: usize| std::array::from_fn(|y| if y >= TALL - n { 0xff } else { 0 });
    let left = |n: usize| [((1_u16 << n) - 1) as u8; TALL];
    match c {
        ' ' | '\u{a0}' => [0; TALL],
        '▀' => lower(8).map(|row: u8| !row),
        '▁'..='█' => lower((code - 0x2580) * 2),
        '▉'..='▏' => left(0x2590 - code),
        '▐' => left(4).map(|row| !row),
        '░' => std::array::from_fn(|y| [0x11, 0, 0x44, 0][y % 4]),
        '▒' => std::array::from_fn(|y| [0x55, 0xaa][y % 2]),
        '▓' => std::array::from_fn(|y| [0xee, 0xff, 0xbb, 0xff][y % 4]),
        '▔' => std::array::from_fn(|y| if y < 2 { 0xff } else { 0 }),
        '▕' => [0x80; TALL],
        // Each has some of the quarters: upper left, upper right, lower left, lower right.
        '▖'..='▟' => {
            let quarters = [4, 8, 1, 13, 9, 7, 11, 2, 6, 14][code - 0x2596];
            std::array::from_fn(|y| {
                let two = if y < TALL / 2 { quarters } else { quarters >> 2 };
                ((two & 1) * 0x0f) | ((two >> 1 & 1) * 0xf0)
            })
        }
        '\u{2800}'..='\u{28ff}' => {
            let dots = code - 0x2800;
            std::array::from_fn(|y| {
                // The fourth row was added to braille later, so its bits come last.
                let bits = [[0, 3], [1, 4], [2, 5], [6, 7]][y / 4];
                let on = |bit: usize| (dots >> bit & 1) as u8;
                if matches!(y % 4, 1 | 2) { (on(bits[0]) * 0x06) | (on(bits[1]) * 0x60) } else { 0 }
            })
        }
        _ => {
            let font = [BASIC_FONTS.get(c), LATIN_FONTS.get(c), BOX_FONTS.get(c), GREEK_FONTS.get(c)].into_iter().flatten().next();
            let mark = [0, 0, 0x3c, 0x3c, 0x3c, 0x3c, 0, 0];
            let rows = font.unwrap_or(mark);
            std::array::from_fn(|y| rows[y / 2])
        }
    }
}

fn rgb(color: Option<Color>, own: Rgb) -> Rgb {
    const NAMED: [Rgb; 16] = [
        [0, 0, 0], [205, 49, 49], [13, 188, 121], [229, 229, 16], [36, 114, 200], [188, 63, 188], [17, 168, 205], [204, 204, 204],
        [118, 118, 118], [241, 76, 76], [35, 209, 139], [245, 245, 67], [59, 142, 234], [214, 112, 214], [41, 184, 219], [255, 255, 255],
    ];
    let index = match color {
        None | Some(Color::Reset) => return own,
        Some(Color::Rgb(red, green, blue)) => return [red, green, blue],
        Some(Color::Black) => 0,
        Some(Color::Red) => 1,
        Some(Color::Green) => 2,
        Some(Color::Yellow) => 3,
        Some(Color::Blue) => 4,
        Some(Color::Magenta) => 5,
        Some(Color::Cyan) => 6,
        Some(Color::Gray) => 7,
        Some(Color::DarkGray) => 8,
        Some(Color::LightRed) => 9,
        Some(Color::LightGreen) => 10,
        Some(Color::LightYellow) => 11,
        Some(Color::LightBlue) => 12,
        Some(Color::LightMagenta) => 13,
        Some(Color::LightCyan) => 14,
        Some(Color::White) => 15,
        Some(Color::Indexed(index)) => index,
    };
    match index {
        0..=15 => NAMED[usize::from(index)],
        // A cube of six steps for each color, then grays.
        16..=231 => [(index - 16) / 36, (index - 16) / 6 % 6, (index - 16) % 6].map(|step| if step == 0 { 0 } else { 55 + step * 40 }),
        _ => [8 + (index - 232) * 10; 3],
    }
}

fn encode(wide: usize, tall: usize, raw: &[u8]) -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut chunk = |name: &[u8; 4], data: &[u8]| {
        out.extend((data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend(name);
        out.extend(data);
        let sum = crc(&out[start..]);
        out.extend(sum.to_be_bytes());
    };
    let size = [(wide as u32).to_be_bytes(), (tall as u32).to_be_bytes()].concat();
    // Eight bits for each of red, green and blue.
    chunk(b"IHDR", &[&size[..], &[8, 2, 0, 0, 0]].concat());
    chunk(b"IDAT", &miniz_oxide::deflate::compress_to_vec_zlib(raw, 6));
    chunk(b"IEND", &[]);
    out
}

fn crc(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0, |sum, byte| {
        (0..8).fold(sum ^ u32::from(*byte), |sum, _| if sum & 1 == 1 { sum >> 1 ^ 0xedb8_8320 } else { sum >> 1 })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Style;
    use ratatui::text::Span;

    /// The size, and the color at a place.
    fn read(png: &[u8]) -> (usize, usize, impl Fn(usize, usize) -> Rgb + use<>) {
        let number = |at: usize| u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
        let (wide, tall, size) = (number(16), number(20), number(33));
        assert_eq!(&png[37..41], b"IDAT");
        let raw = miniz_oxide::inflate::decompress_to_vec_zlib(&png[41..41 + size]).unwrap();
        (wide, tall, move |x, y| raw[y * (wide * 3 + 1) + 1 + x * 3..][..3].try_into().unwrap())
    }

    #[test]
    fn a_picture_has_the_colors_of_the_cells() {
        let (red, blue) = (Color::Rgb(200, 10, 20), Color::Rgb(10, 20, 200));
        let lines = [
            Line::from(vec![Span::styled("▀", Style::new().fg(red).bg(blue)), Span::styled("█", Style::new().fg(red).add_modifier(Modifier::REVERSED))]),
            Line::from(Span::styled("▌⣿", Style::new().fg(blue))),
        ];
        let (wide, tall, at) = read(&png(&lines, 4));
        assert_eq!((wide, tall), (32, 32));
        assert_eq!((at(0, 0), at(7, 7), at(0, 8), at(7, 15)), ([200, 10, 20], [200, 10, 20], [10, 20, 200], [10, 20, 200]));
        assert_eq!(at(8, 0), BACK);
        assert_eq!((at(3, 16), at(4, 16), at(9, 17), at(8, 16)), ([10, 20, 200], BACK, [10, 20, 200], BACK));
        // Nothing was drawn there.
        assert_eq!(at(31, 31), BACK);
    }

    #[test]
    fn quarters_and_letters_have_their_shape() {
        assert_eq!((shape('▖')[0], shape('▖')[15]), (0, 0x0f));
        assert_eq!((shape('▟')[0], shape('▟')[15]), (0xf0, 0xff));
        assert_eq!((shape('▙')[0], shape('▙')[15]), (0x0f, 0xff));
        assert_eq!((shape('▚')[0], shape('▚')[15]), (0x0f, 0xf0));
        assert_eq!((shape('▏'), shape('▉')), ([1; TALL], [0x7f; TALL]));
        assert_eq!(shape('▁')[13..], [0, 0xff, 0xff]);
        assert_ne!(shape('a'), shape('b'));
        assert_ne!(shape('│'), shape('─'));
        assert_ne!(shape('◆'), [0; TALL]);
    }

    #[test]
    fn a_large_terminal_has_no_larger_picture_than_models_see() {
        let (wide, tall, _) = read(&png(&vec![Line::from("x"); 50], 400));
        assert_eq!((wide, tall), (1600, 400));
    }
}
