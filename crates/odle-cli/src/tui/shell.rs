//! Colours for shell commands: those that are run, and those in replies.
//!
//! Only what can be told without parsing: names of commands are not coloured, and
//! `"$(f "$x")"` is taken for two strings.

use ratatui::style::{Color, Style};
use ratatui::text::Span;

use super::dim;
use super::text::push;

const KEYWORDS: [&str; 20] = [
    "!", "case", "do", "done", "elif", "else", "esac", "export", "fi", "for", "function", "if", "local", "return",
    "select", "then", "until", "while", "{", "}",
];
const STRING: Style = Style::new().fg(Color::Green);
const CONTROL: Style = Style::new().fg(Color::Magenta);

/// Colours commands line by line.
#[derive(Default)]
pub struct Shell {
    /// The quote of the string that is open.
    quote: Option<char>,
    /// The line that ends the text that a `<<` started.
    heredoc: Option<String>,
    /// Whether the line goes on with the command of the one before.
    continued: bool,
    /// Whether an `in` belongs to a `for` or `case`.
    takes_in: bool,
}

impl Shell {
    pub fn line(&mut self, line: &str) -> Vec<Span<'static>> {
        if let Some(end) = &self.heredoc {
            // `<<-` allows tabs before it.
            if line.trim_start_matches('\t') == end {
                self.heredoc = None;
            }
            return if line.is_empty() { Vec::new() } else { vec![Span::styled(line.to_owned(), STRING)] };
        }
        let mut spans = Vec::new();
        let mut heredoc = None;
        // Whether a command can start here, as only there `done` is a keyword.
        let mut start = !self.continued;
        // Whether this is inside a word, where `#` and `-` mean nothing.
        let mut inside = false;
        let mut at = 0;
        while let Some(first) = line[at..].chars().next() {
            let rest = &line[at..];
            // In a string, `<<` counts only in a command: `"$(cat <<EOF`.
            if heredoc.is_none() && !line[..at].ends_with('<') && (self.quote.is_none() || line[..at].contains("$(")) {
                heredoc = heredoc_end(rest);
            }
            let (length, style) = if let Some(quote) = self.quote {
                match variable(rest) {
                    Some(length) if quote == '"' => (length, Style::new().fg(Color::Yellow)),
                    _ => {
                        if first == quote {
                            self.quote = None;
                        }
                        (if quote == '"' { character(rest) } else { first.len_utf8() }, STRING)
                    }
                }
            } else if let Some(length) = variable(rest) {
                (start, inside) = (false, true);
                (length, Style::new().fg(Color::Yellow))
            } else {
                match first {
                    '"' | '\'' => {
                        self.quote = Some(first);
                        (start, inside) = (false, true);
                        (1, STRING)
                    }
                    '#' if !inside => (rest.len(), dim()),
                    '|' | '&' | ';' | '<' | '>' => {
                        (start, inside) = (!matches!(first, '<' | '>'), false);
                        (1, CONTROL)
                    }
                    '(' | ')' | '`' => {
                        (start, inside) = (true, false);
                        (1, Style::new())
                    }
                    _ if first.is_whitespace() => {
                        inside = false;
                        (first.len_utf8(), Style::new())
                    }
                    '\\' | '$' => {
                        (start, inside) = (false, true);
                        (character(rest), Style::new())
                    }
                    _ => {
                        let length = rest.find(|c: char| c.is_whitespace() || "|&;<>()`\"'\\$".contains(c)).unwrap_or(rest.len());
                        let word = &rest[..length];
                        let keyword = !inside && (start && KEYWORDS.contains(&word) || self.takes_in && word == "in");
                        let flag = !inside && word.len() > 1 && word.starts_with('-');
                        (start, inside) = (keyword, true);
                        if keyword {
                            self.takes_in = matches!(word, "for" | "case" | "select");
                            (length, CONTROL)
                        } else if flag {
                            (word.find('=').unwrap_or(length), Style::new().fg(Color::Cyan))
                        } else {
                            (length, Style::new())
                        }
                    }
                }
            };
            push(&mut spans, &rest[..length], style);
            at += length;
        }
        self.heredoc = heredoc;
        self.continued = line.ends_with('\\');
        spans
    }
}

/// The length of the first character, with the next one if it is escaped.
fn character(text: &str) -> usize {
    let count = if text.starts_with('\\') { 2 } else { 1 };
    text.chars().take(count).map(char::len_utf8).sum()
}

/// The length of the `$name` or `${name}` that `text` starts with.
fn variable(text: &str) -> Option<usize> {
    let name = text.strip_prefix('$')?;
    match name.chars().next()? {
        '{' => Some(name.find('}').map_or(text.len(), |end| end + 2)),
        c if c.is_ascii_alphabetic() || c == '_' => {
            Some(1 + name.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(name.len()))
        }
        c if c.is_ascii_digit() || "?@#*!$-".contains(c) => Some(2),
        _ => None,
    }
}

/// What ends the text that `text` announces: `EOF` for `<<'EOF'`.
fn heredoc_end(text: &str) -> Option<String> {
    let name = text.strip_prefix("<<")?;
    let name = name.strip_prefix('-').unwrap_or(name).trim_start().trim_start_matches(['\'', '"', '\\']);
    let end = name.find(|c: char| !c.is_ascii_alphanumeric() && c != '_').unwrap_or(name.len());
    // Not a shift, as in `$((1 << 2))`.
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_').then(|| name[..end].to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each coloured piece of `script`, after the first letter of its colour.
    fn colors(script: &str) -> String {
        let mut shell = Shell::default();
        let mut out = Vec::new();
        for line in script.lines() {
            let spans = shell.line(line);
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
        assert_eq!(colors("ls -la --color=no a-b 2>&1 | wc # all"), "C:-la|C:--color|M:>&|M:||D:# all");
        assert_eq!(colors(r#"echo "a $b\"" '$c' ${d:-1}x#y $? \"#), "G:\"a |Y:$b|G:\\\"\"|G:'$c'|Y:${d:-1}|Y:$?");
    }

    #[test]
    fn keywords_only_where_a_command_starts() {
        assert_eq!(colors("for f in in; do echo done; done"), "M:for|M:in|M:;|M:do|M:;|M:done");
        assert_eq!(colors("echo \\\nif\nif x"), "M:if");
    }

    #[test]
    fn text_over_lines() {
        assert_eq!(colors("git commit -m \"a\n\nit's\" -q"), "C:-m|G:\"a|G:it's\"|C:-q");
        assert_eq!(colors("cat <<'EOF' > x\nit's\nEOF\nif"), "M:<<|G:'EOF'|M:>|G:it's|G:EOF|M:if");
        assert_eq!(colors("f \"$(cat <<EOF\na \"b\nEOF\n)\" -x"), "G:\"$(cat <<EOF|G:a \"b|G:EOF|G:)\"|C:-x");
        assert_eq!(colors("cat <<< word\nif"), "M:<<<|M:if");
    }

    #[test]
    fn commands_that_are_cut_off() {
        for script in ["\"a\\", "'é", "é\\", "$", "${", "\"$", "<<", "<<'", "\\é", "-", "#"] {
            colors(script);
        }
    }
}
