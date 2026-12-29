//! The status bar: how full the context is, the cost, model, effort and directory.

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use odla_core::cache::CacheMiss;
use odla_core::duration;
use odla_core::model::{Effort, ReplyTime, Usage};

use super::dim;

const BAR: usize = 16;
/// Minutes after which a cache may be gone, as in pi.
const FORGOTTEN: u64 = 5;
const LIVE_AFTER: Duration = Duration::from_millis(500);
const LIVE_GAP: Duration = Duration::from_secs(1);

struct Sample {
    first: Instant,
    last: Instant,
    characters: usize,
}

/// Output tokens per second: a guess during a reply, then what was reported.
#[derive(Default)]
pub struct Speed {
    live: Option<Sample>,
    characters: usize,
    last: Option<(f64, bool)>,
}

impl Speed {
    pub fn delta(&mut self, text: &str) {
        self.delta_at(text, Instant::now());
    }

    fn delta_at(&mut self, text: &str, now: Instant) {
        if text.is_empty() {
            return;
        }
        let characters = text.chars().count();
        self.characters += characters;
        if let Some(sample) = self.live.as_mut().filter(|sample| now - sample.last < LIVE_GAP) {
            sample.last = now;
            sample.characters += characters;
        } else {
            // The first chunk arrived before any of the time we can measure.
            self.live = Some(Sample { first: now, last: now, characters: 0 });
        }
    }

    /// Forget the reply so far, which failed or was stopped.
    pub fn drop_reply(&mut self) {
        self.live = None;
        self.characters = 0;
    }

    pub fn reply(&mut self, usage: &Usage, time: ReplyTime) {
        let tokens = usage.output_tokens.filter(|tokens| *tokens > 0).map_or(guess(self.characters), |tokens| tokens as f64);
        let (time, average) = match time {
            ReplyTime::Streamed(time) => (time, false),
            ReplyTime::EndToEnd(time) => (time, true),
        };
        if tokens > 0.0 && time >= ReplyTime::MIN_SAMPLE {
            self.last = Some((tokens / time.as_secs_f64(), average));
        }
        self.drop_reply();
    }

    pub fn span(&self) -> Option<Span<'static>> {
        self.span_at(Instant::now())
    }

    /// The speed as words, for /stats.
    pub fn text(&self) -> Option<String> {
        self.span().map(|span| span.content.trim().to_owned())
    }

    fn span_at(&self, now: Instant) -> Option<Span<'static>> {
        if let Some(sample) = &self.live {
            let time = sample.last - sample.first;
            if time >= LIVE_AFTER && now - sample.last < LIVE_GAP {
                let rate = guess(sample.characters) / time.as_secs_f64();
                return Some(Span::styled(format!("{rate:.0} tok/s"), Style::new().fg(Color::Green)));
            }
        }
        self.last.map(|(rate, average)| {
            let label = if average { " tok/s avg" } else { " tok/s" };
            Span::styled(format!("{rate:.0}{label}"), dim())
        })
    }
}

/// About four characters are a token, as in pi.
fn guess(characters: usize) -> f64 {
    characters as f64 / 4.0
}

/// A bar that fills up with the context, with its label inside.
pub fn bar(context: Option<(u64, Option<u64>)>, cost: Option<f64>) -> Vec<Span<'static>> {
    let percent = context.and_then(|(used, window)| Some((used * 100 / window.filter(|window| *window > 0)?).min(100)));
    let mut label = percent.map_or("–".into(), |percent| format!("{percent}%"));
    if let Some(cost) = cost {
        label += &format!(" ${cost:.2}");
    }
    let width = BAR.max(label.chars().count() + 2);
    let text: Vec<char> = format!("{label:^width$}").chars().collect();
    let percent = percent.unwrap_or_default() as usize;
    let (full, empty) = text.split_at((percent * width + 50) / 100);
    // The colors of the bars in pi and Claude Code. Fixed ones, because the
    // text on them has to be readable in any theme.
    let fill = match percent {
        95.. => Color::Rgb(255, 50, 50),
        90.. => Color::Rgb(220, 60, 60),
        70.. => Color::Rgb(255, 140, 0),
        50.. => Color::Rgb(255, 191, 0),
        30.. => Color::Rgb(200, 200, 0),
        _ => Color::Rgb(80, 200, 80),
    };
    let part = |text: &[char], fg, bg| Span::styled(text.iter().collect::<String>(), Style::new().fg(fg).bg(bg));
    vec![part(full, Color::Rgb(0, 0, 0), fill), part(empty, Color::Rgb(235, 235, 235), Color::Rgb(55, 55, 55))]
}

/// Such as `Sol-6.2 500k XH`. The colors here and of the directory are muted, and
/// of a middle brightness, to be readable on a dark and on a light background.
/// `color` is the provider's, when an extension gives one; without it, the
/// blue every model had.
pub fn model(name: &str, window: Option<u64>, effort: Option<Effort>, color: Option<Color>) -> Vec<Span<'static>> {
    let color = color.unwrap_or(Color::Rgb(97, 145, 214));
    let mut spans = vec![Span::styled(name.to_owned(), Style::new().fg(color).add_modifier(Modifier::BOLD))];
    spans.extend(window.map(self::window));
    if let Some(effort) = effort {
        let (label, style) = level(effort);
        spans.extend([Span::raw(" "), Span::styled(label, style)]);
    }
    spans
}

/// A short name for the effort, in a color that is hotter the more it is.
fn level(effort: Effort) -> (&'static str, Style) {
    let (label, color) = match effort {
        Effort::Off => return ("off", dim()),
        Effort::Minimal => ("min", Color::Rgb(120, 140, 160)),
        Effort::Low => ("L", Color::Rgb(110, 160, 100)),
        Effort::Medium => ("M", Color::Rgb(196, 160, 60)),
        Effort::High => ("H", Color::Rgb(222, 125, 50)),
        Effort::XHigh => ("XH", Color::Rgb(220, 70, 70)),
        Effort::Max => ("Max", Color::Rgb(165, 100, 220)),
    };
    (label, Style::new().fg(color).add_modifier(Modifier::BOLD))
}

/// The directory and its Git branch. To fit in `room` columns, the first
/// directories of the path are left out, but never the last one.
pub fn place(path: &str, branch: Option<&str>, room: usize) -> Vec<Span<'static>> {
    let branch = branch.map(|branch| Span::styled(format!(" ({branch})"), dim()));
    let room = room.saturating_sub(branch.as_ref().map_or(0, Span::width));
    let mut shown = path.to_owned();
    let mut rest = path;
    while Span::raw(shown.as_str()).width() > room {
        let Some((_, end)) = rest.split_once('/').filter(|(_, end)| !end.is_empty()) else { break };
        rest = end;
        shown = format!("…/{rest}");
    }
    let path = Span::styled(shown, Style::new().fg(Color::Rgb(70, 155, 145)));
    [path].into_iter().chain(branch).collect()
}

/// The percentage of the request that came from the cache, if the provider tells.
pub fn cached(usage: &Usage) -> Option<u64> {
    let input = usage.input_tokens.filter(|tokens| *tokens > 0)?;
    Some((usage.cached_input_tokens? * 100 / input).min(100))
}

pub fn missed(miss: &CacheMiss) -> String {
    let why = if miss.model_changed {
        " after a change of model".into()
    } else if miss.idle.as_secs() >= FORGOTTEN * 60 {
        format!(" after {}", duration::human(miss.idle))
    } else {
        String::new()
    };
    // Below a cent says no more than the bar's own rounding, as in pi.
    let cost = miss.cost.filter(|cost| *cost >= 0.01).map_or(String::new(), |cost| format!(" (${cost:.2} extra)"));
    format!("Cache miss{why}: {} tokens{cost}.", tokens(miss.tokens))
}

/// Such as `84.6k` and `1M`.
pub fn tokens(count: u64) -> String {
    let (size, unit) = match count {
        // From here on it would round to 1000k.
        999_950.. => (count as f64 / 1e6, "M"),
        1000.. => (count as f64 / 1e3, "k"),
        _ => return count.to_string(),
    };
    format!("{}{unit}", format!("{size:.1}").trim_end_matches(".0"))
}

/// What goes behind the name of a model.
pub fn window(tokens: u64) -> Span<'static> {
    Span::styled(format!(" {}", size(tokens)), dim())
}

/// The size of a context window, such as `272k` and `1M`: rounded more than [`tokens`].
fn size(window: u64) -> String {
    tokens(if window < 1_000_000 { (window + 500) / 1000 * 1000 } else { window })
}

/// The Git branch that `directory` is on. Reads Git's files, as this is asked
/// after every tool call.
pub fn branch(directory: &Path) -> Option<String> {
    let git = directory.ancestors().map(|parent| parent.join(".git")).find(|git| git.exists())?;
    // In a worktree, a file says where the directory is.
    let git = match fs::read_to_string(&git) {
        Ok(text) => git.parent()?.join(text.strip_prefix("gitdir: ")?.trim_end()),
        Err(_) => git,
    };
    let head = fs::read_to_string(git.join("HEAD")).ok()?;
    let head = head.trim_end();
    Some(head.strip_prefix("ref: refs/heads/").or(head.get(..7))?.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(context: Option<(u64, Option<u64>)>, cost: Option<f64>) -> Vec<String> {
        bar(context, cost).into_iter().map(|span| span.content.into_owned()).collect()
    }

    #[test]
    fn the_bar_fills_up() {
        assert_eq!(parts(Some((100, Some(200))), Some(0.374)), ["   50% $", "0.37    "].map(|part| part.to_owned()));
        assert_eq!(parts(Some((300, Some(200))), None), ["      100%      ", ""]);
        assert_eq!(parts(None, None), ["", "       –        "]);
        assert_eq!(parts(Some((5, None)), None), ["", "       –        "]);
    }

    #[test]
    fn token_counts_are_short() {
        let counts = [999, 1000, 84_640, 272_000, 999_999, 1_000_000, 1_250_000];
        assert_eq!(counts.map(tokens), ["999", "1k", "84.6k", "272k", "1M", "1M", "1.2M"]);
    }

    #[test]
    fn the_model_has_its_window_and_effort() {
        let text = |window, effort| model("Sol", window, effort, None).iter().map(|span| span.content.as_ref()).collect::<String>();
        let coloured = model("Ember-1.1", None, None, Some(Color::Rgb(170, 110, 210)));
        assert_eq!(coloured[0].style.fg, Some(Color::Rgb(170, 110, 210)));
        assert_eq!(model("Sol", None, None, None)[0].style.fg, Some(Color::Rgb(97, 145, 214)));
        assert_eq!(text(Some(500_000), Some(Effort::XHigh)), "Sol 500k XH");
        assert_eq!(text(Some(1_048_576), Some(Effort::High)), "Sol 1M H");
        assert_eq!(text(Some(262_144), None), "Sol 262k");
        assert_eq!(text(Some(999_999), None), "Sol 1M");
        assert_eq!(text(None, Some(Effort::Max)), "Sol Max");
    }

    #[test]
    fn a_long_path_loses_its_start() {
        let text = |path, branch, room| place(path, branch, room).iter().map(|span| span.content.as_ref()).collect::<String>();
        assert_eq!(text("~/repos/odla", Some("main"), 19), "~/repos/odla (main)");
        assert_eq!(text("~/repos/odla", Some("main"), 18), "…/odla (main)");
        assert_eq!(text("/a/bc/def", None, 8), "…/bc/def");
        assert_eq!(text("~/repos/odla", None, 0), "…/odla");
        assert_eq!(text("/", None, 0), "/");
    }

    #[test]
    fn a_miss_says_why() {
        let miss = |minutes: u64, model_changed, cost| missed(&CacheMiss { tokens: 80_000, cost, idle: Duration::from_secs(minutes * 60), model_changed });
        assert_eq!(miss(1, false, None), "Cache miss: 80k tokens.");
        assert_eq!(miss(12, false, None), "Cache miss after 12m: 80k tokens.");
        assert_eq!(miss(12, true, None), "Cache miss after a change of model: 80k tokens.");
        assert_eq!(miss(12, false, Some(0.42)), "Cache miss after 12m: 80k tokens ($0.42 extra).");
        assert_eq!(miss(1, false, Some(0.004)), "Cache miss: 80k tokens.");
        let usage = Usage::new().input_tokens(200);
        assert_eq!((cached(&usage.clone()), cached(&usage.cached_input_tokens(188))), (None, Some(94)));
    }

    #[test]
    fn speed_is_what_was_reported() {
        let mut speed = Speed::default();
        assert!(speed.span().is_none());
        speed.delta("12345678");
        speed.reply(&Usage::new().output_tokens(100), ReplyTime::Streamed(Duration::from_secs(2)));
        assert_eq!(speed.span().unwrap().content, "50 tok/s");
        // Too short to tell, so the last one stays.
        speed.reply(&Usage::new().output_tokens(4_400), ReplyTime::EndToEnd(Duration::from_millis(99)));
        assert_eq!(speed.span().unwrap().content, "50 tok/s");
        speed.delta("12345678");
        speed.reply(&Usage::new(), ReplyTime::Streamed(Duration::from_secs(1)));
        assert_eq!(speed.span().unwrap().content, "2 tok/s");
        speed.reply(&Usage::new().output_tokens(4_400), ReplyTime::EndToEnd(Duration::from_secs(20)));
        assert_eq!(speed.span().unwrap().content, "220 tok/s avg");
        assert_eq!(speed.text().as_deref(), Some("220 tok/s avg"));
    }

    #[test]
    fn live_speed_does_not_count_waiting_as_streaming() {
        let mut speed = Speed::default();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let chunk = "abcd".repeat(10);
        speed.delta_at("12345678", at(0));
        assert!(speed.span_at(at(600)).is_none());
        speed.delta_at(&chunk, at(600));
        assert_eq!(speed.span_at(at(600)).unwrap().content, "17 tok/s");
        assert_eq!(speed.span_at(at(1200)).unwrap().content, "17 tok/s");
        // The old meter showed 3 tok/s here, with no new output since 600 ms.
        speed.delta_at("", at(3900));
        assert!(speed.span_at(at(4000)).is_none());
        speed.delta_at(&chunk, at(4000));
        assert!(speed.span_at(at(4000)).is_none());
        speed.delta_at(&chunk, at(4500));
        assert_eq!(speed.span_at(at(4500)).unwrap().content, "20 tok/s");
        speed.drop_reply();
        assert!(speed.span_at(at(4500)).is_none());
    }
}
