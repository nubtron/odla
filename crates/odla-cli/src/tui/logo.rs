//! The logo at the start of a new session: Le Odles, "the needles" in Ladin, as they
//! glow at sunset, over the name with a thread through the eye of its o. Only the name
//! most of the time; the mountains when this odla is new here.

use std::fs::File;
use std::path::Path;

use odla_core::paths;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

type Rgb = (u8, u8, u8);

/// Of the big one, in columns; the name is in the middle under the mountains.
const WIDTH: u16 = 38;
/// In pixels, two to a row.
const HEIGHT: u16 = 22;
/// Column, top and steepness of each peak. The highest two are Sass Rigais and Furchetta.
const PEAKS: [(u16, u16, f32); 9] =
    [(2, 14, 1.6), (7, 9, 2.4), (11, 11, 3.0), (15, 1, 3.6), (19, 8, 4.0), (22, 1, 3.6), (27, 7, 3.0), (31, 10, 2.4), (35, 13, 1.8)];
/// The rock in the last sun, from the top down.
const GLOW: [Rgb; 6] = [(255, 226, 150), (255, 178, 92), (255, 126, 78), (238, 88, 88), (190, 72, 98), (120, 62, 98)];
const DUSK: Rgb = (44, 52, 104);
const WOODS: [Rgb; 2] = [(34, 84, 78), (18, 52, 58)];

/// The thread goes in at the eye, passes behind the o and runs on below.
const NAME: [&str; 6] = [
    "                ▲  ▲",
    "                █  █",
    "     ▄▀▀▀▄ ▄▀▀▀▀█  █  ▄▀▀▀▀█",
    "╶────█─╮ █ █    █  █  █    █",
    "      ▀▀▀   ▀▀▀▀▀  ▀▀  ▀▀▀▀▀",
    "       ╰────────────────────────╴",
];
const NAME_WIDTH: u16 = 33;
/// The columns of the letters, over which their colours go.
const LETTERS: (u16, u16) = (5, 27);
const NAME_COLOURS: [Rgb; 4] = [(255, 222, 140), (255, 158, 84), (250, 104, 84), (214, 78, 100)];
const THREAD: Rgb = (120, 190, 230);

/// Whether this odla was not seen here before: the first one, or one installed since
/// the big logo was last shown. Versions do not tell, as most builds have the same.
/// Says so once.
pub fn is_new() -> bool {
    let binary = paths::executable().ok();
    binary.is_some_and(|binary| newer(&binary, &paths::home().join("logo-shown")))
}

/// Whether `binary` is from after `mark`, which is then from now. When that cannot be
/// kept it is not, as otherwise it would be each time.
fn newer(binary: &Path, mark: &Path) -> bool {
    let changed = |path: &Path| path.metadata().and_then(|about| about.modified()).ok();
    let Some(built) = changed(binary) else { return false };
    if changed(mark).is_some_and(|shown| shown >= built) {
        return false;
    }
    let _ = mark.parent().map(std::fs::create_dir_all);
    File::create(mark).and_then(|file| file.set_modified(std::time::SystemTime::now().max(built))).is_ok()
}

/// As much of it as fits.
pub fn lines(big: bool, width: usize) -> Vec<Line<'static>> {
    if width < NAME_WIDTH.into() {
        let letters = "odla".chars().zip(NAME_COLOURS);
        return vec![letters.map(|(letter, colour)| Span::styled(letter.to_string(), Style::new().fg(rgb(colour)))).collect()];
    }
    if !big || width < WIDTH.into() {
        return name(0);
    }
    let mut lines: Vec<_> = (0..HEIGHT).step_by(2).map(|y| (0..WIDTH).map(|x| cell(pixel(x, y), pixel(x, y + 1))).collect()).collect();
    lines.push(Line::default());
    lines.extend(name(2));
    lines
}

fn name(indent: usize) -> Vec<Line<'static>> {
    let (first, last) = LETTERS;
    NAME.iter().map(|row| {
        let letters = (0u16..).zip(row.chars()).map(|(x, c)| {
            let colour = match c {
                '╶' | '─' | '╮' | '╰' | '╴' => THREAD,
                _ => blend(&NAME_COLOURS, f32::from(x.saturating_sub(first)) / f32::from(last - first)),
            };
            Span::styled(c.to_string(), Style::new().fg(rgb(colour)))
        });
        std::iter::once(Span::raw(" ".repeat(indent))).chain(letters).collect()
    }).collect()
}

/// Two pixels, one above the other.
fn cell(top: Option<Rgb>, bottom: Option<Rgb>) -> Span<'static> {
    match (top, bottom) {
        (None, None) => Span::raw(" "),
        (Some(top), None) => Span::styled("▀", Style::new().fg(rgb(top))),
        (None, Some(bottom)) => Span::styled("▄", Style::new().fg(rgb(bottom))),
        (Some(top), Some(bottom)) => Span::styled("▀", Style::new().fg(rgb(top)).bg(rgb(bottom))),
    }
}

fn pixel(x: u16, y: u16) -> Option<Rgb> {
    // The peak in front is the one that is highest here.
    let top = |&(at, top, steep): &(u16, u16, f32)| f32::from(top) + f32::from(x.abs_diff(at)) * steep;
    let peak = PEAKS.iter().min_by(|a, b| top(a).total_cmp(&top(b)))?;
    if f32::from(y) < top(peak) {
        return None;
    }
    // Uneven, as treetops are.
    let trees = 3 + u16::from((x * 7).is_multiple_of(5)) + u16::from(x * 5 % 7 < 2);
    if y >= HEIGHT - trees {
        return Some(blend(&WOODS, f32::from(y + 5 - HEIGHT) / 4.0));
    }
    let rock = blend(&GLOW, f32::from(y) / f32::from(HEIGHT - 1));
    // The sun is on the left.
    Some(if x > peak.0 { blend(&[rock, DUSK], 0.62) } else { rock })
}

/// The colour at `at`, from 0 to 1, on the way through `stops`.
fn blend(stops: &[Rgb], at: f32) -> Rgb {
    let at = at.clamp(0.0, 1.0) * (stops.len() - 1) as f32;
    let from = (at as usize).min(stops.len() - 2);
    let (a, b, part) = (stops[from], stops[from + 1], at - from as f32);
    let mix = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * part).round() as u8;
    (mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

fn rgb((red, green, blue): Rgb) -> Color {
    Color::Rgb(red, green, blue)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_the_width() {
        for width in 4..60 {
            for big in [false, true] {
                assert!(lines(big, width).iter().all(|line| line.width() <= width), "{big} at {width}");
            }
        }
        assert_eq!([lines(true, 38).len(), lines(true, 37).len(), lines(false, 80).len(), lines(true, 32).len()], [18, 6, 6, 1]);
    }

    #[test]
    fn is_new_once_for_each_binary() {
        let dir = tempfile::tempdir().unwrap();
        let (binary, mark) = (dir.path().join("odla"), dir.path().join("home/logo-shown"));
        assert!(!newer(&binary, &mark), "there is no binary");
        let built = File::create(&binary).unwrap();
        assert!(newer(&binary, &mark));
        assert!(!newer(&binary, &mark));
        built.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60)).unwrap();
        assert!(newer(&binary, &mark));
        assert!(!newer(&binary, &mark));
    }
}
