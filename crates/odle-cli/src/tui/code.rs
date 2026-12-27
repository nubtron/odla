//! Which languages have colours, and those of all but Lua and shell.

use ratatui::style::{Color, Style};
use ratatui::text::Span;

use super::dim;
use super::lua::{Lua, quoted};
use super::shell::Shell;
use super::text::push;

/// Of Rust, JavaScript, Go, C, Java and the like. One list for all, as a word that is
/// a keyword only elsewhere is rare.
const BRACES: &str = "abstract as async await break case catch chan class const constexpr continue crate default defer delete do \
    dyn else enum export extends extern final finally fn for from fun func function go goto guard if impl implements import in \
    instanceof interface internal let loop match mod move mut namespace new of operator override package private protected pub \
    public range readonly ref return select self sizeof static struct super switch template this throw throws trait try type \
    typedef typename typeof union unsafe use using val var virtual void volatile where while yield";
const PYTHON: &str = "and as assert async await break case class continue def del elif else except finally for from global if \
    import in is lambda match nonlocal not or pass raise return self try while with yield";
const SQL: &str = "add all alter and as asc between by case check column conflict constraint create cross default delete desc \
    distinct drop else end exists foreign from full group having if in index inner insert into is join key left like limit not \
    offset on or order outer over partition primary references returning right select set table then union unique update using \
    values view when where with";
const VALUES: &str = "true false null nil none undefined";

pub enum Code {
    Lua(Lua),
    Shell(Shell),
    Diff,
    Other(Other),
}

impl Code {
    /// For the language of a code block.
    pub fn new(name: &str) -> Option<Self> {
        let other = |kind, keywords, comments, quotes| Some(Self::Other(Other { kind, keywords, comments, quotes, open: None }));
        match name.to_ascii_lowercase().as_str() {
            "lua" => Some(Self::Lua(Lua::default())),
            "bash" | "sh" | "shell" | "zsh" => Some(Self::Shell(Shell::default())),
            "diff" | "patch" => Some(Self::Diff),
            "rust" | "rs" => other(Kind::Rust, BRACES, "//", "\""),
            "javascript" | "js" | "jsx" | "typescript" | "ts" | "tsx" | "go" | "c" | "h" | "cpp" | "c++" | "hpp" | "java" | "kotlin"
            | "kt" | "swift" | "csharp" | "cs" | "c#" | "zig" => other(Kind::Braces, BRACES, "//", "\"'`"),
            "python" | "py" => other(Kind::Python, PYTHON, "#", "\"'"),
            "sql" => other(Kind::Sql, SQL, "--", "'\""),
            "json" | "jsonc" | "json5" => other(Kind::Settings, "", "//", "\""),
            "toml" | "yaml" | "yml" | "ini" => other(Kind::Settings, "", "#", "\"'"),
            _ => None,
        }
    }

    pub fn line(&mut self, line: &str) -> Vec<Span<'static>> {
        match self {
            Self::Lua(lua) => lua.line(line),
            Self::Shell(shell) => shell.line(line),
            Self::Diff => {
                let style = match line.chars().next() {
                    Some('+') => Style::new().fg(Color::Green),
                    Some('-') => Style::new().fg(Color::Red),
                    Some('@') => Style::new().fg(Color::Cyan),
                    _ => Style::new(),
                };
                vec![Span::styled(line.to_owned(), style)]
            }
            Self::Other(other) => other.line(line),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Rust,
    Braces,
    Python,
    Sql,
    Settings,
}

/// Colours what most languages have in common.
pub struct Other {
    kind: Kind,
    /// With spaces between them.
    keywords: &'static str,
    /// What starts a comment up to the end of the line.
    comments: &'static str,
    quotes: &'static str,
    /// How the string or comment that a line left open ends, and its style.
    open: Option<(&'static str, Style)>,
}

impl Other {
    fn line(&mut self, line: &str) -> Vec<Span<'static>> {
        let mut spans = Vec::new();
        let mut at = 0;
        while at < line.len() {
            let (length, style) = self.token(&line[..at], &line[at..]);
            push(&mut spans, &line[at..at + length], style);
            at += length;
        }
        spans
    }

    /// The length and style of what `rest` starts with, which comes after `before`.
    fn token(&mut self, before: &str, rest: &str) -> (usize, Style) {
        let string = Style::new().fg(Color::Green);
        let value = Style::new().fg(Color::Yellow);
        let name = Style::new().fg(Color::Cyan);
        if let Some((end, style)) = self.open.take() {
            return self.long(rest, 0, end, style);
        }
        // In YAML, `a#b` is no comment.
        if rest.starts_with(self.comments) && (self.comments != "#" || before.is_empty() || before.ends_with(char::is_whitespace)) {
            return (rest.len(), dim());
        }
        if matches!(self.kind, Kind::Rust | Kind::Braces | Kind::Sql) && rest.starts_with("/*") {
            return self.long(rest, 2, "*/", dim());
        }
        if self.kind == Kind::Python {
            for quotes in ["\"\"\"", "'''"] {
                if rest.starts_with(quotes) {
                    return self.long(rest, 3, quotes, string);
                }
            }
        }
        if self.kind == Kind::Braces && rest.starts_with('`') {
            return self.long(rest, 1, "`", string);
        }
        let first = rest.chars().next().unwrap_or_default();
        // What a setting is called: `"a": 1`, `a: 1` and `a = 1`.
        let is_key = |after: &str| self.kind == Kind::Settings && after.trim_start().starts_with([':', '=']);
        if self.quotes.contains(first) {
            let length = quoted(rest, first);
            return (length, if is_key(&rest[length..]) { name } else { string });
        }
        // Not the start of a lifetime.
        if self.kind == Kind::Rust && first == '\'' {
            let length = quoted(rest, first);
            let is_char = rest[1..].starts_with('\\') || rest.chars().nth(2) == Some('\'');
            return if is_char { (length, string) } else { (1, Style::new()) };
        }
        let dashes = self.kind == Kind::Settings;
        let more = |c: char| c.is_alphanumeric() || c == '_' || (dashes && c == '-');
        if !more(first) {
            return (first.len_utf8(), Style::new());
        }
        if first.is_ascii_digit() {
            // The point of `1.5`, but not of `1.max(2)` or `1..2`.
            let point = |at: usize| rest[at..].starts_with('.') && rest[at + 1..].starts_with(|c: char| c.is_ascii_digit());
            let end = rest.char_indices().find(|(at, c)| !more(*c) && !point(*at)).map_or(rest.len(), |(at, _)| at);
            return (end, value);
        }
        let length = rest.find(|c| !more(c)).unwrap_or(rest.len());
        let (word, after) = rest.split_at(length);
        let has = |words: &str, word: &str| words.split_whitespace().any(|known| known == word);
        let keyword = if self.kind == Kind::Sql { has(self.keywords, &word.to_ascii_lowercase()) } else { has(self.keywords, word) };
        let style = if is_key(after) {
            name
        } else if keyword && !before.ends_with('.') {
            Style::new().fg(Color::Magenta)
        } else if has(VALUES, &word.to_ascii_lowercase()) {
            value
        } else if self.kind == Kind::Settings {
            Style::new()
        } else if after.starts_with('(') || after.starts_with("!(") {
            name
        } else if self.kind != Kind::Sql && first.is_uppercase() {
            Style::new().fg(Color::Blue)
        } else {
            Style::new()
        };
        (length, style)
    }

    /// Up to and with `end`, looked for after `from`, or all of `rest` if it is on a later line.
    fn long(&mut self, rest: &str, from: usize, end: &'static str, style: Style) -> (usize, Style) {
        match rest[from..].find(end) {
            Some(at) => (from + at + end.len(), style),
            None => {
                self.open = Some((end, style));
                (rest.len(), style)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each coloured piece of `source`, after the first letter of its colour.
    fn colors(language: &str, source: &str) -> String {
        let mut code = Code::new(language).unwrap();
        let mut out = Vec::new();
        for line in source.lines() {
            let spans = code.line(line);
            assert_eq!(spans.iter().map(|span| span.content.as_ref()).collect::<String>(), line);
            out.extend(spans.iter().filter_map(|span| Some(format!("{}:{}", &span.style.fg?.to_string()[..1], span.content))));
        }
        out.join("|")
    }

    #[test]
    fn tokens() {
        assert_eq!(colors("rust", "fn f<'a>(x: &'a Foo) { x.match('\\'', 1.5) } // é"), "M:fn|B:Foo|C:match|G:'\\''|Y:1.5|D:// é");
        assert_eq!(colors("ts", "const a = `b\nc` + null"), "M:const|G:`b|G:c`|Y:null");
        assert_eq!(colors("py", "def f():\n  \"\"\"a\n  b\"\"\" # c"), "M:def|C:f|G:\"\"\"a|G:  b\"\"\"|D:# c");
        assert_eq!(colors("rust", "1u8.pow(2); 0..3"), "Y:1u8|C:pow|Y:2|Y:0|Y:3");
        assert_eq!(colors("sql", "SELECT a -- b"), "M:SELECT|D:-- b");
        assert_eq!(colors("json", "{\"a\": \"b\", \"c\": true}"), "C:\"a\"|G:\"b\"|C:\"c\"|Y:true");
        assert_eq!(colors("yaml", "a-b: c#d # e"), "C:a-b|D:# e");
        assert_eq!(colors("diff", "@@ 1\n-a\n+b\n c"), "C:@@ 1|R:-a|G:+b");
        assert_eq!(colors("c", "/* a\nb */ int"), "D:/* a|D:b */");
    }

    #[test]
    fn code_that_is_cut_off() {
        for language in ["rust", "js", "py", "sql", "json", "toml"] {
            for source in ["'", "'é", "\"a\\", "`", "/*", "/", "\"\"\"", "é", "1.", "\\", "'\\", "-", ""] {
                colors(language, source);
            }
        }
    }
}
