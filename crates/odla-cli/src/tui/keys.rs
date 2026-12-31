//! What the keys do in the prompt: `keys` in `init.lua` goes before what is set here,
//! and that before what extensions suggest. Esc and Ctrl+C always stop and close
//! things, and in menus and dialogs the keys are fixed.

use std::collections::BTreeMap;

use anyhow::{Context, bail, ensure};
use crossterm::event::{KeyEvent, KeyModifiers};
use odla_core::dialog::{Key, Press};
use serde_json::Value;

use super::dialog;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Submit,
    Newline,
    FollowUp,
    Recall,
    NextEffort,
    Stash,
    PasteImage,
    ToggleResults,
    ToggleThinking,
    ToggleCompact,
    ParkDialog,
    Exit,
}

/// Each with its name in `init.lua`, and what /help says that its key does.
const ACTIONS: [(Action, &str, &str); 12] = [
    (Action::Submit, "submit", "sends or steers"),
    (Action::Newline, "newline", "inserts a newline"),
    (Action::FollowUp, "follow-up", "queues a follow-up"),
    (Action::Recall, "recall", "recalls pending steering"),
    (Action::NextEffort, "next-effort", "cycles thinking"),
    (Action::Stash, "stash", "stashes what you typed until you have sent something else, or brings it back"),
    (Action::PasteImage, "paste-image", "pastes an image, as the path of a file that the model can look at"),
    (Action::ToggleResults, "toggle-results", "hides or shows what tools gave"),
    (Action::ToggleThinking, "toggle-thinking", "shows or hides what the model thinks"),
    (Action::ToggleCompact, "toggle-compact", "shows the chat and the calls that are running"),
    (Action::ParkDialog, "park-dialog", "puts a script's dialog aside to write to the model, or brings it back"),
    (Action::Exit, "exit", "exits when nothing is typed"),
];

const DEFAULTS: [(&str, &str); 15] = [
    ("enter", "submit"),
    ("shift+enter", "newline"),
    // For terminals that do not tell Shift+Enter from Enter.
    ("ctrl+j", "newline"),
    ("alt+enter", "follow-up"),
    ("alt+up", "recall"),
    ("shift+tab", "next-effort"),
    ("ctrl+s", "stash"),
    // As in pi's extension.
    ("ctrl+alt+s", "stash"),
    ("ctrl+v", "paste-image"),
    ("ctrl+o", "toggle-results"),
    ("ctrl+t", "toggle-thinking"),
    ("ctrl+e", "toggle-compact"),
    ("ctrl+g", "park-dialog"),
    ("ctrl+d", "exit"),
    ("ctrl+l", "/model"),
];

const NAMED: [(&str, Key); 14] = [
    ("enter", Key::Enter),
    ("esc", Key::Esc),
    ("tab", Key::Tab),
    ("space", Key::Char(' ')),
    ("backspace", Key::Backspace),
    ("delete", Key::Delete),
    ("up", Key::Up),
    ("down", Key::Down),
    ("left", Key::Left),
    ("right", Key::Right),
    ("home", Key::Home),
    ("end", Key::End),
    ("pageup", Key::PageUp),
    ("pagedown", Key::PageDown),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Binding {
    Action(Action),
    /// A `/command` or `!command`, run as if it was typed and sent.
    Run(String),
}

impl Binding {
    fn parse(text: &str) -> anyhow::Result<Self> {
        if text.starts_with(['/', '!']) {
            ensure!(!text.trim_start_matches(['/', '!']).trim().is_empty(), "`{text}` names no command");
            return Ok(Self::Run(text.into()));
        }
        let found = ACTIONS.iter().find(|(_, name, _)| *name == text).map(|(action, ..)| Self::Action(*action));
        found.with_context(|| format!("there is no `{text}`; there is {}, or a /command or !command", ACTIONS.map(|(_, name, _)| name).join(", ")))
    }
}

/// `None` is for a key that the user took what it did from.
pub struct Keys(Vec<(Press, Option<Binding>)>);

impl Keys {
    /// With what is wrong with those of the user and of extensions, which are left out.
    pub fn new(set: &BTreeMap<String, Value>, suggested: impl IntoIterator<Item = (&'static str, &'static str)>) -> (Self, Vec<String>) {
        let mut keys = Self(Vec::new());
        let mut problems = Vec::new();
        for (key, what) in set {
            if let Err(error) = keys.set(key, what) {
                problems.push(format!("init.lua: keys[\"{key}\"]: {error:#}"));
            }
        }
        for (key, what) in DEFAULTS.into_iter().chain(suggested) {
            match parse(key).and_then(|press| Ok((press, Binding::parse(what)?))) {
                Ok((press, _)) if keys.get(press).is_some() => {}
                Ok((press, binding)) => keys.0.push((press, Some(binding))),
                Err(error) => problems.push(format!("An extension cannot use the key {key}: {error:#}")),
            }
        }
        (keys, problems)
    }

    fn set(&mut self, key: &str, what: &Value) -> anyhow::Result<()> {
        let press = parse(key)?;
        ensure!(self.get(press).is_none(), "this key is set twice");
        let binding = match what {
            Value::Bool(false) => None,
            Value::String(what) => Some(Binding::parse(what)?),
            _ => bail!("give the name of an action, a /command or !command, or `false`"),
        };
        self.0.push((press, binding));
        Ok(())
    }

    fn get(&self, press: Press) -> Option<&Option<Binding>> {
        self.0.iter().find(|(one, _)| *one == press).map(|(_, binding)| binding)
    }

    pub fn find(&self, key: KeyEvent) -> Option<&Binding> {
        // Others, such as Super, have no name here.
        let known = KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT;
        if !known.contains(key.modifiers) {
            return None;
        }
        self.get(normal(dialog::press(key)?))?.as_ref()
    }

    /// The keys for `action`, as the user reads them.
    pub fn of(&self, action: Action) -> Option<String> {
        let keys: Vec<String> = self.0.iter().filter(|(_, binding)| *binding == Some(Binding::Action(action))).map(|(press, _)| label(*press)).collect();
        (!keys.is_empty()).then(|| keys.join(" or "))
    }

    /// The keys and what each does, as the user reads them: what /help lists under Keys.
    pub fn bindings(&self) -> Vec<(String, String)> {
        let actions = ACTIONS.iter().filter_map(|(action, _, about)| Some((self.of(*action)?, (*about).to_owned())));
        let commands = self.0.iter().filter_map(|(press, binding)| match binding {
            Some(Binding::Run(command)) => Some((label(*press), format!("runs {command}"))),
            _ => None,
        });
        actions.chain(commands).collect()
    }

}

/// One form for what terminals report in several.
fn normal(mut press: Press) -> Press {
    match press.key {
        Key::BackTab => (press.key, press.shift) = (Key::Tab, true),
        Key::Char(c) if c.is_ascii_uppercase() => (press.key, press.shift) = (Key::Char(c.to_ascii_lowercase()), true),
        // Shift is already in what it types.
        Key::Char(c) if !c.is_alphabetic() => press.shift = false,
        _ => {}
    }
    press
}

/// The key that `name` is, such as `ctrl+shift+k`. It must be one that can be set.
fn parse(name: &str) -> anyhow::Result<Press> {
    let lower = name.to_lowercase();
    let mut rest = lower.as_str();
    let mut press = Press::from(Key::Esc);
    loop {
        let (modifier, after) = rest.split_once('+').unwrap_or_default();
        match modifier {
            "ctrl" => press.ctrl = true,
            "alt" => press.alt = true,
            "shift" => press.shift = true,
            _ => break,
        }
        rest = after;
    }
    let mut chars = rest.chars();
    press.key = match (chars.next(), chars.next()) {
        (Some(c), None) => Key::Char(c),
        _ => {
            let named = NAMED.iter().find(|(name, _)| *name == rest).map(|(_, key)| *key);
            let function = || rest.strip_prefix('f')?.parse().ok().filter(|number| (1..=12).contains(number)).map(Key::F);
            named.or_else(function).with_context(|| {
                format!("there is no key `{rest}`; write one like ctrl+k, alt+shift+k, f5 or {}", NAMED.map(|(name, _)| name).join(", "))
            })?
        }
    };
    ensure!(press.key != Key::Esc && !(press.ctrl && press.key == Key::Char('c')), "Esc and Ctrl+C cannot be changed");
    ensure!(!matches!(press.key, Key::Char(_)) || press.ctrl || press.alt, "this types something, so add ctrl or alt");
    Ok(normal(press))
}

fn label(press: Press) -> String {
    let key = match press.key {
        Key::Char(c) if c != ' ' => c.to_uppercase().to_string(),
        Key::F(number) => format!("F{number}"),
        key => {
            let name = NAMED.iter().find(|(_, one)| *one == key).map_or("", |(name, _)| name);
            match name {
                "pageup" => "Page Up".into(),
                "pagedown" => "Page Down".into(),
                _ => name[..1].to_uppercase() + &name[1..],
            }
        }
    };
    let modifiers = [(press.ctrl, "Ctrl+"), (press.alt, "Alt+"), (press.shift, "Shift+")];
    modifiers.into_iter().filter(|(on, _)| *on).map(|(_, name)| name).collect::<String>() + &key
}

#[cfg(test)]
mod tests {
    use crossterm::event::KeyCode;
    use serde_json::json;

    use super::*;

    const CTRL: KeyModifiers = KeyModifiers::CONTROL;
    const ALT: KeyModifiers = KeyModifiers::ALT;
    const SHIFT: KeyModifiers = KeyModifiers::SHIFT;
    const NONE: KeyModifiers = KeyModifiers::NONE;

    fn keys(set: Value, suggested: &[(&'static str, &'static str)]) -> (Keys, Vec<String>) {
        Keys::new(&serde_json::from_value(set).unwrap(), suggested.iter().copied())
    }

    fn found(keys: &Keys, code: KeyCode, modifiers: KeyModifiers) -> Option<Binding> {
        keys.find(KeyEvent::new(code, modifiers)).cloned()
    }

    fn run(command: &str) -> Option<Binding> {
        Some(Binding::Run(command.into()))
    }

    #[test]
    fn the_defaults_hold_unless_changed() {
        let (keys, problems) = keys(json!({"ctrl+s": false, "Ctrl+L": "/tree", "ctrl+enter": "submit", "alt+shift+g": "!git status"}), &[]);
        assert_eq!(problems, [""; 0]);
        assert_eq!(found(&keys, KeyCode::Char('s'), CTRL), None);
        assert_eq!(found(&keys, KeyCode::Char('s'), CTRL | ALT), Some(Binding::Action(Action::Stash)));
        assert_eq!(found(&keys, KeyCode::Char('l'), CTRL), run("/tree"));
        assert_eq!(found(&keys, KeyCode::Char('l'), NONE), None);
        assert_eq!(found(&keys, KeyCode::Char('l'), CTRL | KeyModifiers::SUPER), None);
        assert_eq!(keys.of(Action::Submit).unwrap(), "Ctrl+Enter or Enter");
        let bindings = keys.bindings();
        assert_eq!(bindings[0], ("Ctrl+Enter or Enter".to_owned(), "sends or steers".to_owned()));
        assert_eq!(bindings[1], ("Shift+Enter or Ctrl+J".to_owned(), "inserts a newline".to_owned()));
        assert!(bindings.contains(&("Alt+Shift+G".to_owned(), "runs !git status".to_owned())));
        assert!(bindings.contains(&("Ctrl+E".to_owned(), "shows the chat and the calls that are running".to_owned())));
        assert!(keys.bindings().contains(&("Ctrl+L".to_owned(), "runs /tree".to_owned())));
    }

    #[test]
    fn a_key_is_the_same_however_it_is_reported() {
        let (keys, _) = keys(json!({"shift+alt+g": "/diff", "ctrl++": "/log", "alt+?": "/help", "ctrl+space": "/jobs"}), &[]);
        for (code, modifiers) in [(KeyCode::Char('G'), ALT | SHIFT), (KeyCode::Char('G'), ALT), (KeyCode::Char('g'), ALT | SHIFT)] {
            assert_eq!(found(&keys, code, modifiers), run("/diff"));
        }
        for (code, modifiers) in [(KeyCode::BackTab, SHIFT), (KeyCode::BackTab, NONE), (KeyCode::Tab, SHIFT)] {
            assert_eq!(found(&keys, code, modifiers), Some(Binding::Action(Action::NextEffort)));
        }
        assert_eq!(found(&keys, KeyCode::Char('+'), CTRL), run("/log"));
        assert_eq!(found(&keys, KeyCode::Char('?'), ALT | SHIFT), run("/help"));
        assert_eq!(found(&keys, KeyCode::Char(' '), CTRL), run("/jobs"));
    }

    #[test]
    fn extensions_get_keys_that_are_free() {
        let suggested = [("alt+r", "/recap"), ("ctrl+l", "/mine"), ("alt+x", "/x"), ("f2", "/two"), ("alt+r", "/late"), ("r", "/r")];
        let (keys, problems) = keys(json!({"alt+x": false, "f2": "/diff"}), &suggested);
        assert_eq!(found(&keys, KeyCode::Char('r'), ALT), run("/recap"));
        assert_eq!(found(&keys, KeyCode::Char('l'), CTRL), run("/model"));
        assert_eq!(found(&keys, KeyCode::Char('e'), CTRL), Some(Binding::Action(Action::ToggleCompact)));
        assert_eq!(found(&keys, KeyCode::Char('x'), ALT), None);
        assert_eq!(found(&keys, KeyCode::F(2), NONE), run("/diff"));
        assert!(problems.len() == 1 && problems[0].contains("the key r: this types something"), "{problems:?}");
    }

    #[test]
    fn a_mistake_is_named_and_the_default_stays() {
        for (key, what, said) in [
            ("ctrl+l", json!("modle"), "there is no `modle`; there is submit, "),
            ("ctrl+l", json!("/ "), "names no command"),
            ("ctrl+l", json!(true), "or `false`"),
            ("cmd+l", json!("/tree"), "there is no key `cmd+l`"),
            ("f13", json!("/tree"), "there is no key `f13`"),
            ("", json!("/tree"), "there is no key ``"),
            ("shift+a", json!("/tree"), "add ctrl or alt"),
            ("esc", json!("/tree"), "cannot be changed"),
            ("ctrl+c", json!(false), "cannot be changed"),
        ] {
            let (keys, problems) = keys(json!({key: what}), &[]);
            assert!(problems.len() == 1 && problems[0].contains(said), "{key}: {problems:?}");
            assert_eq!(found(&keys, KeyCode::Char('l'), CTRL), run("/model"), "{key}");
        }
        assert!(keys(json!({"ctrl+k": "/tree", "Ctrl+K": "/log"}), &[]).1[0].contains("twice"));
    }
}
