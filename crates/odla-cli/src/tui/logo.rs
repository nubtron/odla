//! Spines: the Odles ("the needles" in Ladin) above the name of the agent.

use ratatui::style::{Color, Style};
use ratatui::text::Line;

use super::text::push;

const SNOW: Color = Color::Rgb(255, 241, 217);
const MARK: [(usize, &str); 7] = [
    (10, "╱╲"),
    (7, "╱╲╱  ╲╱╲"),
    (2, "╱╲╱╲╱   ╷  ╷ ╲╱╲"),
    (0, "╭───╮ ╭───┤  │ ╭───╮"),
    (0, "│   │ │   │  │ │   │"),
    (0, "╰───╯ ╰───╯  ╰ ╰───┘"),
    (0, "╶──────────────────╴❯"),
];
const STARS: [(f64, usize, char); 6] = [
    (0.08, 1, '·'), (0.28, 2, '✦'), (0.36, 0, '·'),
    (0.70, 1, '·'), (0.78, 2, '✧'), (0.94, 0, '·'),
];

pub fn lines(width: usize, big: bool) -> Vec<Line<'static>> {
    if width < 21 {
        return vec![Line::styled(&"odla"[..width.min(4)], SNOW)];
    }
    let big = big && width >= 46;
    let w = if big { width.min(84) } else { 21 };
    let top = if big { 2 } else { 0 };
    let mut rows = vec![Line::raw(" ".repeat((width - w) / 2)); MARK.len() + 2 * top];
    let mut letters = MARK.map(|(_, s)| s.chars());
    for x in 0..w {
        let column = big.then(|| valley(x as f64, w as f64));
        for (y, row) in rows.iter_mut().enumerate() {
            let mut style = Style::default();
            let mut ch = ' ';
            if let Some(pixel) = &column {
                let bottom = pixel(2 * y + 1);
                if bottom != Color::Reset {
                    style = style.bg(bottom);
                }
                let upper = pixel(2 * y);
                if upper != Color::Reset {
                    ch = '▀';
                    style = style.fg(upper);
                }
                for (u, level, star) in STARS {
                    if y == level && x == (u * w as f64) as usize {
                        ch = star;
                        style = style.fg(Color::from_u32(0xffd7a9));
                    }
                }
            }
            // Keep the spaces inside the wordmark as text, on the lower pixel's colour.
            if let Some(i) = y.checked_sub(top).filter(|&i| i < MARK.len())
                && x >= (w - 21) / 2 + MARK[i].0
                && let Some(c) = letters[i].next()
            {
                ch = c;
                style = style.fg(match c {
                    '╱' => Color::from_u32(0xffca79),
                    '╲' => Color::from_u32(0xff855e),
                    _ if i == 6 => Color::from_u32(0x78cfd5),
                    _ => SNOW,
                });
            }
            push(&mut row.spans, ch.encode_utf8(&mut [0; 4]), style);
        }
    }
    rows
}

fn mix(a: u32, b: u32, t: f64) -> u32 {
    let channel = |shift: u32| {
        let value = |rgb: u32| ((rgb >> shift) & 255) as f64;
        (value(a) * (1.0 - t) + value(b) * t).round() as u32
    };
    channel(16) << 16 | channel(8) << 8 | channel(0)
}

// Two pixels per terminal row. Each ridge is a skyline of overlapping triangles.
fn valley(x: f64, w: f64) -> impl Fn(usize) -> Color {
    let u = x / (w - 1.0);
    let v = (u - 0.5).abs() * 2.0;
    let ridge = |peaks: &[(f64, f64, f64)]| {
        let height = peaks.iter().map(|&(p, r, h)| h * (1.0 - (u - p).abs() / r)).fold(0.0, f64::max);
        1.0 - (height + 0.013 * (x * 1.6).sin())
    };
    let far = ridge(&[
        (0.0, 0.18, 0.61), (0.16, 0.22, 0.48), (0.245, 0.23, 0.55), (0.7, 0.14, 0.41),
        (0.8, 0.17, 0.53), (0.89, 0.21, 0.7), (1.0, 0.09, 0.43),
    ]);
    let middle = ridge(&[
        (0.0, 0.19, 0.56), (0.09, 0.24, 0.43), (0.38, 0.26, 0.25),
        (0.65, 0.3, 0.22), (0.85, 0.22, 0.42), (1.0, 0.22, 0.53),
    ]);
    let near = ridge(&[
        (0.0, 0.36, 0.42), (0.11, 0.22, 0.28), (0.6, 0.6, 0.16), (0.88, 0.18, 0.3), (1.0, 0.24, 0.46),
    ]);
    let edge = 0.94 - 0.22 * v * v - 0.025 * (x * 0.77).sin();
    let glow = (v.powf(2.4) * 1.86).min(1.0);
    move |z| {
        let t = z as f64 / 21.0;
        if t > edge {
            return Color::Reset;
        }
        Color::from_u32(if t > near {
            mix(0x241f2d, 0x39293d, v)
        } else if t > middle {
            mix(0x302436, 0x6e3c51, v * 0.75)
        } else if t > far {
            mix(0x302435, 0xac5660, v * 0.82)
        } else {
            let sky = if t < 0.34 {
                mix(0x171629, 0x604460, t / 0.34)
            } else if t < 0.56 {
                mix(0x604460, 0xe98074, (t - 0.34) / 0.22)
            } else {
                mix(0xe98074, 0xffca79, ((t - 0.56) * 6.0).min(1.0))
            };
            let sun = (x - (w * 0.145).round()).hypot(z as f64 - 9.0);
            if sun < 2.6 {
                0xffd492
            } else {
                mix(mix(0x211c2c, sky, glow), 0xff9566, (1.0 - sun / 9.0).max(0.0) * 0.58)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn falls_back_to_mark_then_text() {
        for width in 0..=45 {
            let rows = lines(width, true);
            assert_eq!(rows, lines(width, false));
            assert!(rows.iter().all(|line| line.width() <= width));
        }
        assert_eq!(lines(20, true)[0].to_string(), "odla");
        assert_eq!(lines(21, true).len(), 7);
        assert_eq!(lines(46, true).len(), 11);
    }

    #[test]
    fn small_is_centred_and_transparent() {
        let rows = lines(101, false);
        assert_eq!(rows[6].to_string(), format!("{}{}", " ".repeat(40), MARK[6].1));
        assert!(rows.iter().flat_map(|r| &r.spans).all(|s| s.style.bg.is_none()));
        assert!(rows[6].spans.len() <= 2);
    }

    #[test]
    fn sunset_frames_the_original_mark() {
        let rows = lines(100, true);
        assert!(rows.iter().all(|r| r.width() == 92));
        assert!(rows[2].to_string().starts_with(&format!("{}{}✦", " ".repeat(8), "▀".repeat(23))));
        for (i, (_, text)) in MARK.iter().enumerate() {
            assert!(rows[i + 2].to_string().contains(*text));
        }
        assert_eq!(valley(12.0, 84.0)(9), Color::from_u32(0xffd492));
        assert_eq!(rows[10].to_string().trim(), "▀▀▀     ▀▀");
    }
}
