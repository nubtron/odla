//! Colours for Lua: the scripts the model runs, and those in its replies.

use ratatui::style::{Color, Style};
use ratatui::text::Span;

use super::dim;
use super::text::push;

const KEYWORDS: [&str; 19] = [
    "and", "break", "do", "else", "elseif", "end", "for", "function", "goto", "if", "in", "local", "not", "or",
    "repeat", "return", "then", "until", "while",
];

/// Colours a script line by line.
#[derive(Default)]
pub struct Lua {
    /// How the long string or comment that a line left open ends, and its style.
    open: Option<(String, Style)>,
}

impl Lua {
    pub fn line(&mut self, mut rest: &str) -> Vec<Span<'static>> {
        let mut spans = Vec::new();
        while !rest.is_empty() {
            let (length, style) = self.token(rest);
            push(&mut spans, &rest[..length], style);
            rest = &rest[length..];
        }
        spans
    }

    /// The length and style of what `rest` starts with. The script may be cut off
    /// or wrong, so anything has to do.
    fn token(&mut self, rest: &str) -> (usize, Style) {
        let string = Style::new().fg(Color::Green);
        let value = Style::new().fg(Color::Yellow);
        if let Some((end, style)) = self.open.take() {
            return self.long(rest, 0, end, style);
        }
        if let Some(comment) = rest.strip_prefix("--") {
            return match long_bracket(comment) {
                Some(end) => self.long(rest, 2 + end.len(), end, dim()),
                None => (rest.len(), dim()),
            };
        }
        if let Some(end) = long_bracket(rest) {
            return self.long(rest, end.len(), end, string);
        }
        let first = rest.chars().next().unwrap_or_default();
        let word = |more: fn(char) -> bool| rest.find(|c: char| !more(c)).unwrap_or(rest.len());
        match first {
            '"' | '\'' => (quoted(rest, first), string),
            '0'..='9' => (word(|c| c.is_ascii_alphanumeric() || c == '.'), value),
            'a'..='z' | 'A'..='Z' | '_' => {
                let length = word(|c| c.is_ascii_alphanumeric() || c == '_');
                let style = match &rest[..length] {
                    "true" | "false" | "nil" => value,
                    name if KEYWORDS.contains(&name) => Style::new().fg(Color::Magenta),
                    // A call can also be `f "text"` or `f {}`.
                    _ if rest[length..].trim_start().starts_with(['(', '"', '\'', '{']) => Style::new().fg(Color::Cyan),
                    _ => Style::new(),
                };
                (length, style)
            }
            _ => (first.len_utf8(), Style::new()),
        }
    }

    /// Up to and with `end`, looked for after `from`, or all of `rest` if it is on a later line.
    fn long(&mut self, rest: &str, from: usize, end: String, style: Style) -> (usize, Style) {
        let length = match rest[from..].find(&end) {
            Some(at) => from + at + end.len(),
            None => {
                self.open = Some((end, style));
                rest.len()
            }
        };
        (length, style)
    }
}

/// What ends the long bracket that `text` starts with: `]==]` for `[==[`.
fn long_bracket(text: &str) -> Option<String> {
    let inner = text.strip_prefix('[')?;
    let level = inner.len() - inner.trim_start_matches('=').len();
    inner[level..].starts_with('[').then(|| format!("]{}]", "=".repeat(level)))
}

/// The length of the string that `text` starts with.
pub fn quoted(text: &str, quote: char) -> usize {
    let mut chars = text.char_indices().skip(1);
    while let Some((at, c)) = chars.next() {
        if c == quote {
            return at + 1;
        }
        if c == '\\' {
            chars.next();
        }
    }
    text.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each coloured piece of `script`, after the first letter of its colour.
    fn colors(script: &str) -> String {
        let mut lua = Lua::default();
        let mut out = Vec::new();
        for line in script.lines() {
            let spans = lua.line(line);
            assert_eq!(spans.iter().map(|span| span.content.as_ref()).collect::<String>(), line);
            for span in spans {
                if let Some(color) = span.style.fg {
                    out.push(format!("{}:{}", &color.to_string()[..1], span.content));
                }
            }
        }
        out.join("|")
    }

    #[test]
    fn tokens() {
        assert_eq!(colors("local n = f(0x1F, nil) -- end"), "M:local|C:f|Y:0x1F|Y:nil|D:-- end");
        assert_eq!(colors(r#"read "a\"b" .. 'é' .. ending"#), r#"C:read|G:"a\"b"|G:'é'"#);
        assert_eq!(colors("t[a[1]] = é"), "Y:1");
    }

    #[test]
    fn long_brackets_go_on_over_lines() {
        assert_eq!(colors("x = [==[ if\n]] 1\n]==] if"), "G:[==[ if|G:]] 1|G:]==]|M:if");
        assert_eq!(colors("--[[ a\nb ]] 1"), "D:--[[ a|D:b ]]|Y:1");
    }

    #[test]
    fn scripts_that_are_cut_off() {
        for script in ["\"a\\", "'é", "[==", "--[[", "[[", "--", "1.", "\\"] {
            colors(script);
        }
    }
}
