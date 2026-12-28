//! A hint in the empty prompt, picked once per idle spell.

use std::hash::{BuildHasher, RandomState};
use std::time::{Duration, Instant};

use ratatui::style::{Color, Style};
use ratatui::text::Span;

use super::keys::{Action, Keys};

const AFTER: Duration = Duration::from_secs(5 * 60);
// The prompt has a fixed dark background, regardless of the terminal theme.
const GREY: Style = Style::new().fg(Color::Rgb(143, 151, 164));

#[derive(Default)]
pub enum Tip {
    #[default]
    Hidden,
    Waiting(Instant),
    Shown(String),
}

impl Tip {
    pub fn wait(&mut self, idle: bool, now: Instant) {
        if !idle {
            *self = Self::Hidden;
        } else if matches!(self, Self::Hidden) {
            *self = Self::Waiting(now + AFTER);
        }
    }

    pub fn at(&self) -> Option<Instant> {
        match self {
            Self::Waiting(at) => Some(*at),
            _ => None,
        }
    }

    pub fn show(&mut self, keys: &Keys) {
        let tips = choices(keys);
        let at = RandomState::new().hash_one(0) as usize % tips.len();
        *self = Self::Shown(format!("💡 {}", tips[at]));
    }

    pub fn span(&self) -> Option<Span<'static>> {
        match self {
            Self::Shown(text) => Some(Span::styled(text.clone(), GREY)),
            _ => None,
        }
    }
}

fn choices(keys: &Keys) -> Vec<String> {
    let commands = [
        "/reply answers the last reply part by part.",
        "Esc twice opens the session tree.",
        "/fork-tmux continues a copy in another tmux pane.",
        "!! runs a shell command without showing it to the model.",
    ];
    let shortcuts = [
        (Action::ToggleResults, "toggles tool results."),
        (Action::ToggleThinking, "shows or hides the model’s thinking."),
        (Action::ToggleCompact, "toggles the compact chat view."),
        (Action::NextEffort, "cycles how much the model thinks."),
        (Action::Recall, "brings pending steering back to the prompt."),
        (Action::Stash, "stashes or restores your draft."),
        (Action::PasteImage, "pastes an image from the clipboard."),
        (Action::FollowUp, "queues a follow-up."),
    ];
    commands.into_iter().map(str::to_owned).chain(shortcuts.into_iter().filter_map(|(action, about)| {
        Some(format!("{} {about}", keys.of(action)?))
    })).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wakes_once_per_idle_spell() {
        let (keys, _) = Keys::new(&Default::default(), []);
        let mut tip = Tip::default();
        let start = Instant::now();
        let due = start + Duration::from_secs(300);
        tip.wait(true, start);
        tip.wait(true, due - Duration::from_secs(1));
        assert_eq!(tip.at(), Some(due));
        assert!(tip.span().is_none());

        tip.show(&keys);
        let shown = tip.span().unwrap();
        assert!(shown.content.starts_with("💡 "));
        assert_eq!(shown.style, GREY);
        tip.wait(true, due);
        assert_eq!(tip.span(), Some(shown));
        assert_eq!(tip.at(), None);

        tip.wait(false, due);
        assert!(tip.span().is_none());
        assert_eq!(tip.at(), None);
        tip.wait(true, due);
        assert_eq!(tip.at(), Some(due + AFTER));
    }

    #[test]
    fn shortcut_tips_follow_the_keymap() {
        let settings = serde_json::from_value(serde_json::json!({
            "ctrl+o": false, "f2": "toggle-results", "ctrl+t": false,
        })).unwrap();
        let (keys, _) = Keys::new(&settings, []);
        let tips = choices(&keys);
        assert!(tips.iter().any(|tip| tip == "F2 toggles tool results."));
        assert!(!tips.iter().any(|tip| tip.contains("Ctrl+O") || tip.contains("thinking.")));
    }
}
