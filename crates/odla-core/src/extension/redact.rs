//! Hides secrets in tool results before the model sees them, or they are
//! saved in the session. Opt in with `extensions.redact = true`, or a table
//! with `values`, literal strings that are never shown. `false` turns it off.
//!
//! This is not a sandbox: the model runs commands as the user and can encode
//! a secret inside a script to get it past a scan. It stops the usual
//! accident -- a token printed by a command, or read from a `.env` file,
//! ending up in the context, the provider's logs and the session file.
//!
//! Only results that go to the model are changed. What a Lua script gets
//! from its own calls stays whole, so a script can use a secret (pass it to
//! a command, say) without printing it.
//!
//! Speed matters: this runs on the agent thread, for every result. So there
//! are no regular expressions. Two Aho-Corasick automata -- one pass over
//! the text for every literal anchor and known secret at once -- find
//! candidates, and a small handwritten check judges each one: a known
//! prefix followed by that many token characters, a keyword followed by
//! `=` or `:` and a value, and so on. Clean text matches nothing, allocates
//! nothing, and costs one SIMD scan.

use std::collections::BTreeSet;
use std::sync::Arc;

use aho_corasick::{AhoCorasick, AhoCorasickBuilder, MatchKind};
use anyhow::{ensure, Result};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;

use super::{Extension, Loader};
use crate::tools::ToolOutput;

pub const NAME: &str = "redact";
const REDACTED: &str = "[REDACTED]";

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// Literal strings that are never shown, however short the list.
    values: Vec<String>,
}

/// How an anchor is judged. The pattern that matched says which.
enum Anchor {
    /// A known token prefix. `min` is the shortest whole token, prefix included.
    Prefix { min: usize },
    /// `AKIA`/`ASIA` and exactly 16 more uppercase letters or digits.
    Aws,
    /// A JWT: token characters and at least two dots.
    Jwt,
    /// `-----BEGIN ... PRIVATE KEY-----` to its end line.
    PrivateKey,
    /// `://user:password@` -- only the password goes.
    Url,
    /// A keyword such as `api_key`, then `=` or `:` and a value.
    Assignment,
    /// `Bearer`/`Basic`, then the token after it.
    AuthScheme,
}

/// Known prefixes, each with the shortest token worth hiding. Long enough
/// that an ordinary word that happens to contain one is left alone.
const PREFIXES: &[(&str, usize)] = &[
    ("sk-proj-", 28),
    ("sk_live_", 24),
    ("sk-", 23),
    ("ghp_", 24),
    ("gho_", 24),
    ("ghu_", 24),
    ("ghs_", 24),
    ("ghr_", 24),
    ("github_pat_", 31),
    ("glpat-", 26),
    ("npm_", 24),
    ("xoxb-", 20),
    ("xoxp-", 20),
    ("xoxa-", 20),
    ("xoxr-", 20),
    ("xoxs-", 20),
    ("AIza", 35),
];

/// Keywords whose value is a secret. Matched without regard to case. A bare
/// `auth` is missing on purpose: it sits inside `author`.
const KEYWORDS: &[&str] = &[
    "api_key",
    "api-key",
    "apikey",
    "access_token",
    "access-token",
    "auth_token",
    "auth-token",
    "client_secret",
    "client-secret",
    "secret_key",
    "secret-key",
    "private_key",
    "private-key",
    "password",
    "passwd",
    "credential",
    "credentials",
    "secret",
    "authorization",
    "token",
];

struct Span {
    start: usize,
    end: usize,
    /// Longer anchors first where two cover the same span, as `sk-` sits
    /// inside `sk-proj-`.
    anchor: usize,
    replace: String,
}

pub struct Redact {
    /// Literal secrets: the user's `values` and secret-looking environment
    /// variables. `None` when there are none.
    exact: Option<AhoCorasick>,
    sensitive: AhoCorasick,
    anchors: Vec<Anchor>,
    words: AhoCorasick,
    word_kinds: Vec<Anchor>,
}

fn automaton(patterns: Vec<String>, insensitive: bool) -> Result<AhoCorasick> {
    Ok(AhoCorasickBuilder::new().ascii_case_insensitive(insensitive).match_kind(MatchKind::LeftmostLongest).build(patterns)?)
}

/// The values of environment variables whose names say they are secret, as
/// a command's output echoing its environment would show them. A variable
/// that merely points at a file (`TOKEN_FILE=/...`) is not one.
fn env_secrets(vars: impl IntoIterator<Item = (String, String)>) -> Vec<String> {
    const NAMES: &[&str] = &["KEY", "TOKEN", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL", "CREDENTIALS", "AUTH"];
    let mut found = BTreeSet::new();
    for (name, value) in vars {
        let named = name.split(['_', '-']).any(|part| NAMES.contains(&part.to_ascii_uppercase().as_str()));
        if named && value.len() >= 8 && !value.starts_with(['/', '.']) && !value.starts_with("~/") {
            found.insert(value);
        }
    }
    found.into_iter().collect()
}

/// Of `bytes` from `from`, the end of the run for which `in_run` holds.
fn run_end(bytes: &[u8], mut at: usize, in_run: impl Fn(u8) -> bool) -> usize {
    while bytes.get(at).is_some_and(|byte| in_run(*byte)) {
        at += 1;
    }
    at
}

fn token_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

/// Whether a match can start at `start`: not in the middle of a word, so
/// the `sk-` in `task-...` does not count.
fn boundary(bytes: &[u8], start: usize) -> bool {
    start == 0 || !(bytes[start - 1].is_ascii_alphanumeric() || matches!(bytes[start - 1], b'_' | b'-' | b'.'))
}

/// Values that look like secrets but are placeholders or ordinary words.
/// Only called on the rare candidate, so it may allocate.
fn placeholder(value: &str) -> bool {
    if value.is_empty() || value.starts_with(['<', '[']) {
        return true;
    }
    if value.bytes().all(|byte| byte == value.as_bytes()[0]) || value.bytes().all(|byte| matches!(byte, b'*' | b'x' | b'X')) {
        return true;
    }
    let lower = value.to_ascii_lowercase();
    matches!(lower.as_str(), "true" | "false" | "null" | "undefined" | "none")
        || ["example", "placeholder", "redacted", "your-", "your_", "xxxx", "todo", "changeme", "change-me"].iter().any(|word| lower.contains(word))
}

/// The span of the value after a keyword, at `at`: spaces, an optional
/// quote of a JSON key, `=` or `:`, spaces, an optional opening quote, then
/// the value. `None` when what follows is not an assignment of a plausible
/// secret -- a call such as `get_token()` is not one, and neither is the
/// word in `password: required`.
fn assignment(text: &str, mut at: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let blank = |at: &mut usize| {
        while matches!(bytes.get(*at), Some(b' ' | b'\t')) {
            *at += 1;
        }
    };
    blank(&mut at);
    if matches!(bytes.get(at), Some(b'"' | b'\'')) {
        at += 1;
    }
    blank(&mut at);
    let colon = match bytes.get(at) {
        Some(b':') => {
            at += 1;
            if bytes.get(at) == Some(&b'=') {
                at += 1;
            }
            true
        }
        Some(b'=') => {
            at += 1;
            false
        }
        _ => return None,
    };
    blank(&mut at);
    let quote = match bytes.get(at) {
        Some(quote @ (b'"' | b'\'')) => {
            at += 1;
            Some(*quote)
        }
        _ => None,
    };
    let start = at;
    while let Some(byte) = bytes.get(at) {
        let stop = match quote {
            Some(open) => *byte == open || *byte == b'\n',
            None => byte.is_ascii_whitespace() || matches!(byte, b',' | b';' | b'}' | b']' | b')' | b'>' | b'`' | b'('),
        };
        if stop {
            break;
        }
        at += 1;
    }
    if bytes.get(at) == Some(&b'(') {
        return None; // a call, not a value
    }
    let mut end = at;
    while end > start && bytes[end - 1] == b'.' {
        end -= 1;
    }
    let value = &text[start..end];
    if value.len() < 8 || placeholder(value) {
        return None;
    }
    // After `:` an unquoted plain word is usually prose or a type; `=` in
    // configuration is a stronger signal and needs no such guard.
    if colon && quote.is_none() && !(value.len() >= 12 || value.bytes().any(|byte| !byte.is_ascii_alphabetic())) {
        return None;
    }
    Some((start, end))
}

/// The span of the token after `Bearer`/`Basic`, at `at`.
fn auth_scheme(text: &str, mut at: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let start_of_blanks = at;
    while matches!(bytes.get(at), Some(b' ' | b'\t')) {
        at += 1;
    }
    if at == start_of_blanks {
        return None;
    }
    let start = at;
    let mut end = run_end(bytes, at, |byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'=' | b'+' | b'/'));
    while end > start && bytes[end - 1] == b'.' {
        end -= 1;
    }
    let value = &text[start..end];
    (value.len() >= 8 && !placeholder(value)).then_some((start, end))
}

impl Redact {
    fn new(values: Vec<String>) -> Result<Self> {
        let exact = if values.is_empty() { None } else { Some(automaton(values, false)?) };
        let mut patterns = Vec::new();
        let mut anchors = Vec::new();
        for (text, min) in PREFIXES {
            patterns.push((*text).to_string());
            anchors.push(Anchor::Prefix { min: *min });
        }
        for (text, anchor) in [
            ("AKIA", Anchor::Aws),
            ("ASIA", Anchor::Aws),
            ("eyJ", Anchor::Jwt),
            ("-----BEGIN", Anchor::PrivateKey),
            ("://", Anchor::Url),
        ] {
            patterns.push(text.to_string());
            anchors.push(anchor);
        }
        let sensitive = automaton(patterns, false)?;
        let mut words: Vec<String> = KEYWORDS.iter().map(|word| (*word).to_string()).collect();
        let mut word_kinds: Vec<Anchor> = KEYWORDS.iter().map(|_| Anchor::Assignment).collect();
        for scheme in ["bearer", "basic"] {
            words.push(scheme.to_string());
            word_kinds.push(Anchor::AuthScheme);
        }
        let words = automaton(words, true)?;
        Ok(Self { exact, sensitive, anchors, words, word_kinds })
    }

    /// Judge one anchor match. `Some` is the span to replace, and with what.
    fn judged(&self, text: &str, start: usize, end: usize, anchor: &Anchor) -> Option<(usize, usize, String)> {
        let bytes = text.as_bytes();
        let keep = |upto: usize| format!("{}[REDACTED]", &text[start..upto]);
        match anchor {
            Anchor::Prefix { min } => {
                if !boundary(bytes, start) {
                    return None;
                }
                let stop = run_end(bytes, start, token_char);
                (stop - start >= *min).then(|| (start, stop, keep(end)))
            }
            Anchor::Aws => {
                if !boundary(bytes, start) {
                    return None;
                }
                let stop = run_end(bytes, end, |byte| byte.is_ascii_uppercase() || byte.is_ascii_digit());
                (stop == end + 16).then(|| (start, stop, keep(end)))
            }
            Anchor::Jwt => {
                if !boundary(bytes, start) {
                    return None;
                }
                let mut stop = run_end(bytes, start, |byte| token_char(byte) || byte == b'.');
                while stop > start && bytes[stop - 1] == b'.' {
                    stop -= 1;
                }
                let token = &text[start..stop];
                (token.len() >= 20 && token.matches('.').count() >= 2).then(|| (start, stop, REDACTED.to_string()))
            }
            Anchor::PrivateKey => {
                let header_end = end + text[end..].find("-----")?;
                if !text[end..header_end].contains("PRIVATE KEY") {
                    return None;
                }
                let stop = match text[start..].find("-----END") {
                    Some(relative) => {
                        let line = start + relative + "-----END".len();
                        line + text[line..].find("-----").map_or(0, |close| close + 5)
                    }
                    None => text.len(),
                };
                Some((start, stop, "[REDACTED PRIVATE KEY]".to_string()))
            }
            Anchor::Url => {
                let stop = run_end(bytes, end, |byte| !byte.is_ascii_whitespace() && !matches!(byte, b'/' | b'"' | b'\'' | b'<' | b'>' | b'`'));
                let segment = &text[end..stop];
                let colon = segment.find(':')?;
                let at = segment.find('@')?;
                (colon > 0 && at > colon + 1).then(|| (end + colon + 1, end + at, REDACTED.to_string()))
            }
            Anchor::Assignment => assignment(text, end).map(|(start, end)| (start, end, REDACTED.to_string())),
            Anchor::AuthScheme => auth_scheme(text, end).map(|(start, end)| (start, end, REDACTED.to_string())),
        }
    }

    /// The text with secrets hidden, or `None` when there was nothing to hide.
    fn text(&self, text: &str) -> Option<String> {
        let mut spans: Vec<Span> = Vec::new();
        if let Some(exact) = &self.exact {
            spans.extend(exact.find_iter(text).map(|found| Span { start: found.start(), end: found.end(), anchor: found.end() - found.start(), replace: REDACTED.to_string() }));
        }
        for found in self.sensitive.find_iter(text) {
            if let Some((start, end, replace)) = self.judged(text, found.start(), found.end(), &self.anchors[found.pattern().as_usize()]) {
                spans.push(Span { start, end, anchor: found.end() - found.start(), replace });
            }
        }
        for found in self.words.find_iter(text) {
            let (start, keyword_end) = (found.start(), found.end());
            if !boundary(text.as_bytes(), start) {
                continue;
            }
            if let Some((start, end, replace)) = self.judged(text, start, keyword_end, &self.word_kinds[found.pattern().as_usize()]) {
                spans.push(Span { start, end, anchor: found.end() - found.start(), replace });
            }
        }
        if spans.is_empty() {
            return None;
        }
        spans.sort_by(|a, b| a.start.cmp(&b.start).then_with(|| b.anchor.cmp(&a.anchor)).then_with(|| b.end.cmp(&a.end)));
        let mut shown = String::with_capacity(text.len());
        let mut at = 0;
        for span in &spans {
            if span.start < at {
                continue;
            }
            shown.push_str(&text[at..span.start]);
            shown.push_str(&span.replace);
            at = span.end;
        }
        shown.push_str(&text[at..]);
        Some(shown)
    }

    /// A value with its strings hidden, or `None` when nothing changed.
    fn value(&self, value: &Value) -> Option<Value> {
        match value {
            Value::String(text) => self.text(text).map(Value::String),
            Value::Array(items) => {
                let mut changed = false;
                let shown: Vec<Value> = items
                    .iter()
                    .map(|item| match self.value(item) {
                        Some(new) => {
                            changed = true;
                            new
                        }
                        None => item.clone(),
                    })
                    .collect();
                changed.then_some(Value::Array(shown))
            }
            Value::Object(map) => {
                let mut changed = false;
                let mut shown = serde_json::Map::with_capacity(map.len());
                for (key, item) in map {
                    let key = match self.text(key) {
                        Some(new) => {
                            changed = true;
                            new
                        }
                        None => key.clone(),
                    };
                    let item = match self.value(item) {
                        Some(new) => {
                            changed = true;
                            new
                        }
                        None => item.clone(),
                    };
                    shown.insert(key, item);
                }
                changed.then_some(Value::Object(shown))
            }
            _ => None,
        }
    }

    fn output(&self, output: &mut ToolOutput, in_script: bool) {
        if in_script {
            return;
        }
        if let Some(text) = self.text(&output.text) {
            output.text = text;
        }
        if let Some(data) = &output.data
            && let Some(shown) = self.value(data)
        {
            output.data = Some(Arc::new(shown));
        }
    }
}

pub fn load(loader: &Loader) -> Result<Option<Arc<dyn Extension>>> {
    if !loader.is_set() {
        // There is a guard only where the user asked for one.
        return Ok(None);
    }
    let settings: Settings = loader.settings()?;
    for value in &settings.values {
        ensure!(value.len() >= 4, "extensions[{NAME:?}].values entries need at least 4 bytes");
    }
    let mut exact: BTreeSet<String> = env_secrets(std::env::vars()).into_iter().collect();
    exact.extend(settings.values);
    Ok(Some(Arc::new(Redact::new(exact.into_iter().collect())?)))
}

#[async_trait]
impl Extension for Redact {
    fn name(&self) -> &'static str {
        NAME
    }

    async fn tool_result(&self, _call: &crate::message::ToolCall, output: &mut ToolOutput, host: &super::Host) {
        self.output(output, host.in_script());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn redactor() -> Redact {
        Redact::new(vec!["exact-secret-value".to_string()]).unwrap()
    }

    fn shown(text: &str) -> String {
        redactor().text(text).unwrap_or_else(|| text.to_string())
    }

    #[test]
    fn clean_text_is_left_alone_without_allocating_a_copy() {
        assert!(redactor().text("fn main() { let total = price * count; }").is_none());
    }

    #[test]
    fn assignments_hide_their_value_and_keep_the_key() {
        assert_eq!(shown("API_KEY=supersecretvalue OTHER=1"), "API_KEY=[REDACTED] OTHER=1");
        assert_eq!(shown("\"password\": \"correcthorsebattery1\""), "\"password\": \"[REDACTED]\"");
        assert_eq!(shown("token: abcdefghijklmnop"), "token: [REDACTED]");
        assert_eq!(shown("Authorization: Bearer abcdefghijklmnopqrstuvwxyz"), "Authorization: Bearer [REDACTED]");
    }

    #[test]
    fn ordinary_code_and_prose_are_not_assignments() {
        for text in [
            "let token = get_token();",
            "password: required",
            "password: string",
            "api_key = \"your-api-key-here\"",
            "the token is not a value",
        ] {
            assert_eq!(shown(text), text, "{text}");
        }
    }

    #[test]
    fn known_prefixes_hide_the_whole_token() {
        assert_eq!(shown("key is sk-abcdefghijklmnopqrstuvwxyz0123456789 done"), "key is sk-[REDACTED] done");
        assert_eq!(shown("sk-proj-abcdefghijklmnopqrstuvwxyz012345"), "sk-proj-[REDACTED]");
        assert_eq!(shown("ghp_abcdefghijklmnopqrstuvwxyz0123456789"), "ghp_[REDACTED]");
        assert_eq!(shown("AKIAIOSFODNN7EXAMPLE"), "AKIA[REDACTED]");
        assert_eq!(shown("task-12345678901234567890"), "task-12345678901234567890");
        assert_eq!(shown("sk-tooshort"), "sk-tooshort");
    }

    #[test]
    fn a_jwt_and_a_url_password_and_a_key_block_are_hidden() {
        assert_eq!(shown("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signaturepart12345"), "[REDACTED]");
        assert_eq!(shown("https://user:hunter2pass@example.com/x"), "https://user:[REDACTED]@example.com/x");
        assert_eq!(shown("https://example.com/x"), "https://example.com/x");
        let key = "-----BEGIN RSA PRIVATE KEY-----\nabc123\n-----END RSA PRIVATE KEY-----\nafter";
        assert_eq!(shown(key), "[REDACTED PRIVATE KEY]\nafter");
        let cert = "-----BEGIN CERTIFICATE-----\nabc123\n-----END CERTIFICATE-----";
        assert_eq!(shown(cert), cert);
    }

    #[test]
    fn a_known_literal_is_hidden_wherever_it_appears() {
        assert_eq!(shown("it printed exact-secret-value twice"), "it printed [REDACTED] twice");
    }

    #[test]
    fn secret_looking_environment_variables_are_known_secrets() {
        let vars = [
            ("MY_API_KEY".to_string(), "supersecretvalue".to_string()),
            ("AUTHOR".to_string(), "someonesname".to_string()),
            ("SSH_AUTH_SOCK".to_string(), "/tmp/ssh-agent/socket".to_string()),
            ("PLAIN".to_string(), "supersecretvalue".to_string()),
        ];
        assert_eq!(env_secrets(vars), ["supersecretvalue"]);
    }

    #[tokio::test]
    async fn tool_result_hides_secrets_from_the_model() {
        let host = crate::extension::Host::new(|_| None);
        let call = crate::message::ToolCall::from_wire("1", rig_core::message::ToolFunction::new("bash".try_into().unwrap(), json!({})));
        let mut output = ToolOutput::ok("API_KEY=supersecretvalue");
        redactor().tool_result(&call, &mut output, &host).await;
        assert_eq!(output.text, "API_KEY=[REDACTED]");
    }

    #[test]
    fn data_is_hidden_too_but_a_script_gets_its_results_whole() {
        let data = || Some(Arc::new(json!({"nested": ["API_KEY=supersecretvalue"], "n": 1})));
        let mut outer = ToolOutput { text: "API_KEY=supersecretvalue".to_string(), data: data(), ..ToolOutput::ok("") };
        redactor().output(&mut outer, false);
        assert_eq!(outer.text, "API_KEY=[REDACTED]");
        assert_eq!(outer.data, Some(Arc::new(json!({"nested": ["API_KEY=[REDACTED]"], "n": 1}))));
        let mut inner = ToolOutput { text: "API_KEY=supersecretvalue".to_string(), data: data(), ..ToolOutput::ok("") };
        let before = inner.clone();
        redactor().output(&mut inner, true);
        assert_eq!(inner, before);
    }
}
