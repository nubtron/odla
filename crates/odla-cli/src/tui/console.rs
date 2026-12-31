//! What is typed, as a Windows console gives it: all as single keys, also what is pasted.

use std::time::Duration;

use crossterm::event::{Event as Input, KeyCode, KeyEventKind, KeyModifiers, poll, read};

/// Nobody types keys this close to each other, but a paste has them so.
const TOGETHER: Duration = Duration::from_millis(10);

/// The keys that are down.
#[derive(Default)]
pub struct Console(Vec<KeyCode>);

impl Console {
    /// What comes next, with all that comes at once with it.
    pub fn next(&mut self) -> std::io::Result<Vec<Input>> {
        let mut all: Vec<Input> = Vec::new();
        loop {
            if let Some(input) = self.typed(read()?) {
                let input = altgr(input);
                let goes_on = text(&input).is_some();
                all.push(input);
                if !goes_on {
                    break;
                }
            }
            if !poll(TOGETHER)? {
                break;
            }
        }
        Ok(pasted(all))
    }

    /// Leaves out that a key is let go, unless it is what types something: a character
    /// that the keyboard does not have, or one of Alt and digits, comes only so.
    fn typed(&mut self, mut input: Input) -> Option<Input> {
        let Input::Key(key) = &mut input else { return Some(input) };
        if key.kind != KeyEventKind::Release {
            // Of a character in two parts, such as an emoji, only this comes.
            let is_let_go = !matches!(key.code, KeyCode::Char('\u{10000}'..));
            if is_let_go && !self.0.contains(&key.code) {
                self.0.push(key.code);
            }
            return Some(input);
        }
        // With Shift let go first, it is another character than when it was pressed.
        if !self.0.is_empty() {
            let at = self.0.iter().position(|code| *code == key.code).unwrap_or(0);
            self.0.remove(at);
            return None;
        }
        key.kind = KeyEventKind::Press;
        matches!(key.code, KeyCode::Char(_)).then_some(input)
    }
}

/// AltGr comes as Ctrl and Alt. With those two alone a key is a letter or a digit.
fn altgr(mut input: Input) -> Input {
    let both = KeyModifiers::CONTROL | KeyModifiers::ALT;
    if let Input::Key(key) = &mut input
        && key.modifiers.contains(both)
        && matches!(key.code, KeyCode::Char(typed) if !typed.is_ascii_alphanumeric())
    {
        key.modifiers.remove(both);
    }
    input
}

/// What a key adds to the text, if that is all it does.
fn text(input: &Input) -> Option<char> {
    let Input::Key(key) = input else { return None };
    match key.code {
        _ if !KeyModifiers::SHIFT.contains(key.modifiers) => None,
        KeyCode::Char(typed) => Some(typed),
        KeyCode::Enter => Some('\n'),
        KeyCode::Tab => Some('\t'),
        _ => None,
    }
}

/// Lines that came at once are a paste, whose first line must not be sent by itself.
fn pasted(mut all: Vec<Input>) -> Vec<Input> {
    let lines: String = all.iter().map_while(text).collect();
    let keys = lines.chars().count();
    if keys >= 3 && lines.contains('\n') {
        all.splice(..keys, [Input::Paste(lines)]);
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;

    fn keys(text: &str) -> Vec<Input> {
        let code = |typed| match typed { '\n' => KeyCode::Enter, '\t' => KeyCode::Tab, typed => KeyCode::Char(typed) };
        text.chars().map(|typed| Input::Key(KeyEvent::new(code(typed), KeyModifiers::NONE))).collect()
    }

    #[test]
    fn lines_that_come_at_once_are_a_paste() {
        assert_eq!(pasted(keys("one\n\ttwo\n")), [Input::Paste("one\n\ttwo\n".into())]);
        for typed in ["one", "a\n", "\n"] {
            assert_eq!(pasted(keys(typed)), keys(typed));
        }
        let escape = Input::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(pasted([keys("a\nb"), vec![escape.clone()]].concat()), [Input::Paste("a\nb".into()), escape]);
    }

    #[test]
    fn a_character_that_no_key_has_is_typed() {
        let key = |code, kind| Input::Key(KeyEvent::new_with_kind(code, KeyModifiers::NONE, kind));
        let (press, release) = (|typed| key(KeyCode::Char(typed), KeyEventKind::Press), |typed| key(KeyCode::Char(typed), KeyEventKind::Release));
        let mut console = Console::default();
        // Held for long, the next one pressed before, and Shift let go first.
        let inputs = [
            key(KeyCode::Enter, KeyEventKind::Release), press('a'), press('a'), press('b'), release('a'), release('b'),
            press('@'), release('2'), release('€'), press('😀'), release('€'), press('c'), release('c'),
        ];
        let typed: Vec<_> = inputs.into_iter().filter_map(|input| console.typed(input)).collect();
        assert_eq!(typed, ['a', 'a', 'b', '@', '€', '😀', '€', 'c'].map(press));
    }

    #[test]
    fn altgr_types_a_character() {
        let both = KeyModifiers::CONTROL | KeyModifiers::ALT;
        let key = |typed, modifiers| Input::Key(KeyEvent::new(KeyCode::Char(typed), modifiers));
        assert_eq!(altgr(key('@', both)), key('@', KeyModifiers::NONE));
        assert_eq!(altgr(key('a', both)), key('a', both));
        assert_eq!(altgr(key('[', KeyModifiers::ALT)), key('[', KeyModifiers::ALT));
    }
}
