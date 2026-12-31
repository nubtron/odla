//! What a script shows and asks: a dialog in place of the prompt, and panels near it.
//!
//! Its steps are no calls of tools, although they come the same way: one for each key
//! pressed would fill the interface and the history. They only draw, so no extension is
//! asked about them either. All that a script opened closes when it ends.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::time::timeout;

use super::{Tool, ToolCtx, ToolOutput, ToolSpec, parse};
use crate::dialog::{Choices, Dialog, Input, Key, Press, Shown, TextField};
use crate::extension::{Host, parse_color};
use crate::view::{Content, Mood, Block, Chart, ChartKind, Color, Field, Line, Place, Series, Span, Style, View};

pub const NAME: &str = "ui";
/// How to use it in full, for `read`: most sessions never need that.
pub const GUIDE_PATH: &str = "odla://ui.md";
pub const GUIDE: &str = include_str!("ui.md");
/// The most bytes of one view. The interface keeps it for as long as it is shown.
const MAX_VIEW: usize = 256 * 1024;
const CLOSED: &str = "the user closed the dialog with Ctrl+C. Do not open another unless they ask";

/// Only says that scripts have this: [`Screen`] does the work.
pub struct Ui;

#[async_trait]
impl Tool for Ui {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: NAME.into(),
            description: format!(
                "- dialog(title): a full terminal UI that you build, in place of the user's prompt, with keys, lists, text fields and charts. \
                 Use it when the user asks for one, or the work itself calls for it: several things to go through one by one \
                 (findings, failures, hunks), a choice that needs a preview of each option, a form, or a confirmation before \
                 a batch of changes, progress worth watching, or something that moves or can be explored. The loop runs in \
                 the script, so keys and clicks cost no turns and only what it returns reaches you. Ask a single question \
                 in chat, and draw a still diagram there instead of opening one for a snapshot of facts. \
                 Returns ui with ui.show(view), ui.next() for a key, ui.choose(view, options), ui.input(view), ui.snapshot() and ui.close().\n\
                 - panel(key, view): show something near the prompt while the script runs, such as progress (a bar of what is done, \
                 a spark of a metric); without a view, close it. The user goes on typing while it is up, and it is gone when \
                 the script ends, so say in your reply what it showed.\n  \
                 A view is text, or a list of parts such as {{markdown=}}, {{code=, language=}} , {{draw=}} or {{chart=\"line\", series=}}. \
                 Read {GUIDE_PATH} before you first use either: it also has how to draw and animate."
            ),
            parameters: json!({"type": "object", "properties": {"step": {"type": "string"}}, "required": ["step"]}),
        }
    }

    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOutput {
        ToolOutput::error("Only a script can use this")
    }
}

#[derive(Deserialize)]
#[serde(tag = "step", rename_all = "lowercase", deny_unknown_fields)]
enum Step {
    Open { title: Option<String> },
    Show { view: Value },
    Next { timeout: Option<f64> },
    Snapshot,
    Choose {
        view: Option<Value>,
        options: Vec<String>,
        /// From 1, as in Lua.
        at: Option<usize>,
        /// A letter for each option, which chooses it at once.
        keys: Option<String>,
        #[serde(default)]
        row: bool,
    },
    Input { view: Option<Value>, label: Option<String>, text: Option<String> },
    Close {},
    Panel { key: String, view: Option<Value>, place: Option<Where> },
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Where {
    Above,
    Below,
}

/// What one script has open.
pub(crate) struct Screen {
    host: Host,
    id: u64,
    title: String,
    dialog: Option<Dialog>,
    /// The user closed one, and does not get another from this script.
    refused: bool,
    panels: BTreeSet<String>,
}

impl Screen {
    pub fn new(host: Host) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        Self { host, id, title: String::new(), dialog: None, refused: false, panels: BTreeSet::new() }
    }

    pub async fn run(&mut self, arguments: Value) -> ToolOutput {
        let step = match parse(arguments) {
            Ok(step) => step,
            Err(output) => return output,
        };
        match self.step(step).await {
            Ok(data) => ToolOutput { data: Some(data.into()), ..ToolOutput::ok("") },
            Err(why) => ToolOutput::error(why),
        }
    }

    async fn step(&mut self, step: Step) -> Result<Value, String> {
        match step {
            Step::Open { title } => {
                if self.refused {
                    return Err(CLOSED.into());
                }
                if self.dialog.is_some() {
                    // It would wait for the first one for ever.
                    return Err("this script has a dialog open already. Close it first".into());
                }
                self.dialog = self.host.dialog().await;
                self.refused = self.dialog.is_none();
                if self.refused {
                    return Err("there is nobody to ask, or the user closed the dialog".into());
                }
                self.title = title.unwrap_or_default();
                self.data(json!({}))
            }
            Step::Show { view } => {
                let view = self.framed(Some(&view))?;
                self.open()?.show(view);
                self.data(json!({}))
            }
            Step::Next { timeout: seconds } => {
                let dialog = self.open()?;
                let input = match seconds {
                    Some(seconds) => {
                        let seconds = Duration::try_from_secs_f64(seconds).map_err(|_| "timeout is not a number of seconds")?;
                        match timeout(seconds, dialog.next()).await {
                            Ok(input) => input,
                            Err(_) => {
                                let mut got = json!({"key": "timeout"});
                                if let Some(shown) = dialog.shown() { got["shown"] = shown_json(&shown, false); }
                                return self.data(got);
                            }
                        }
                    }
                    None => dialog.next().await,
                };
                let shown = dialog.shown();
                let mut got = match input {
                    Input::Key(press) => json!({"key": name(press)}),
                    Input::Paste(text) => json!({"key": "paste", "text": text}),
                    // Lua counts from 1, as `choose` does.
                    Input::Click { x, y } => json!({"key": "click", "x": x + 1, "y": y + 1}),
                    Input::Resize(_) => json!({"key": "resize"}),
                    // The host keeps these for `shown` and never delivers one;
                    // this arm is only here so the match is whole.
                    Input::Shown(_) => json!({}),
                    Input::Closed => {
                        self.refused = true;
                        json!({})
                    }
                };
                if let Some(shown) = shown { got["shown"] = shown_json(&shown, false); }
                self.data(got)
            }
            Step::Snapshot => {
                // The front end draws after `show`, on its own loop: wait
                // briefly for it to say what it drew, rather than report
                // the view before it. A front end that draws no dialog
                // never reports, and the last one (or none) is returned.
                let before = self.open()?.shown();
                let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
                loop {
                    let shown = self.open()?.shown();
                    if let Some(drawn) = &shown && shown != before {
                        return self.data(json!({"shown": shown_json(drawn, true)}));
                    }
                    if tokio::time::Instant::now() >= deadline {
                        return self.data(json!({"shown": shown_json(&shown.unwrap_or_default(), true)}));
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
            Step::Choose { view, options, at, keys, row } => {
                if options.is_empty() {
                    return Err("options is empty".into());
                }
                let above = self.framed(view.as_ref())?;
                let choices = if row { Choices::buttons(options) } else { Choices::list(options) };
                let mut choices = choices.keys(&keys.unwrap_or_default()).at(at.unwrap_or(1).saturating_sub(1));
                loop {
                    let dialog = self.open()?;
                    // Half is for what they are about.
                    let rows = (dialog.area().height / 2).max(3);
                    dialog.show(above.clone().and("").and(choices.view_within(rows)));
                    match dialog.next().await {
                        Input::Key(Press { key: Key::Esc, .. }) => return self.data(json!({})),
                        Input::Key(press) => if let Some(chosen) = choices.key(press) {
                            return self.data(json!({"chosen": chosen + 1}));
                        },
                        Input::Closed => {
                            self.refused = true;
                            return self.data(json!({}));
                        }
                        Input::Paste(_) | Input::Resize(_) | Input::Click { .. } | Input::Shown(_) => {}
                    }
                }
            }
            Step::Input { view, label, text } => {
                let above = self.framed(view.as_ref())?;
                let label = label.unwrap_or_else(|| "> ".into());
                let mut field = TextField::default();
                field.paste(&text.unwrap_or_default());
                loop {
                    let dialog = self.open()?;
                    dialog.show(above.clone().and("").and(field.view(&label)));
                    match dialog.next().await {
                        Input::Key(Press { key: Key::Enter, .. }) => return self.data(json!({"text": field.text()})),
                        Input::Key(Press { key: Key::Esc, .. }) => return self.data(json!({})),
                        Input::Key(press) => drop(field.key(press)),
                        Input::Paste(text) => field.paste(&text),
                        Input::Resize(_) | Input::Click { .. } | Input::Shown(_) => {}
                        Input::Closed => {
                            self.refused = true;
                            return self.data(json!({}));
                        }
                    }
                }
            }
            Step::Close {} => {
                self.dialog = None;
                Ok(json!({}))
            }
            Step::Panel { key, view, place } => {
                // Scripts that run together must not close each other's.
                let own = format!("{}/{key}", self.id);
                match view {
                    Some(view) => {
                        let place = if matches!(place, Some(Where::Below)) { Place::Below } else { Place::Above };
                        self.host.panel(&own, place, read(&view)?);
                        self.panels.insert(own);
                    }
                    None => if self.panels.remove(&own) {
                        self.host.close_panel(own);
                    },
                }
                Ok(json!({}))
            }
        }
    }

    fn open(&mut self) -> Result<&mut Dialog, String> {
        if self.refused {
            return Err(CLOSED.into());
        }
        self.dialog.as_mut().ok_or_else(|| "the dialog is closed".into())
    }

    /// With the size there is, for `ui.width` and `ui.height`.
    fn data(&self, mut data: Value) -> Result<Value, String> {
        if let Some(dialog) = &self.dialog {
            let area = dialog.area();
            data["width"] = area.width.into();
            // Without the title.
            data["height"] = area.height.saturating_sub(1).into();
        }
        Ok(data)
    }

    /// `view` below a line that says who it is from: a script must not pass for odla,
    /// such as when that asks for an approval.
    fn framed(&self, view: Option<&Value>) -> Result<View, String> {
        let title = Line(vec![
            Span::new("◆ ", Style::ACCENT),
            Span::new(self.title.as_str(), Style::STRONG),
            Span::new(if self.title.is_empty() { "From the agent's script" } else { " · from the agent's script" }, Style::DIM),
        ]);
        let title = View::drawing(vec![title]);
        Ok(match view {
            Some(view) => title.and(read(view)?),
            None => title,
        })
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        for key in std::mem::take(&mut self.panels) {
            self.host.close_panel(key);
        }
    }
}

/// What a front end last drew, as counts or with its lines.
fn shown_json(shown: &Shown, lines: bool) -> Value {
    let mut got = json!({"rows": shown.lines.len(), "clipped_rows": shown.clipped_rows, "clipped_cols": shown.clipped_cols});
    if lines { got["lines"] = json!(shown.lines); }
    got
}

/// `a`, `A`, `enter`, `ctrl+x`, `shift+tab`.
fn name(press: Press) -> String {
    let (key, shift) = match press.key {
        Key::Char(' ') => ("space".into(), press.shift),
        // The character says it.
        Key::Char(c) => (c.to_string(), false),
        Key::BackTab => ("tab".into(), true),
        Key::F(number) => (format!("f{number}"), press.shift),
        key => (format!("{key:?}").to_lowercase(), press.shift),
    };
    let with = [(press.ctrl, "ctrl+"), (press.alt, "alt+"), (shift, "shift+")];
    with.into_iter().filter(|(on, _)| *on).map(|(_, name)| name).chain([key.as_str()]).collect()
}

/// A view as scripts write it: a part or a list of parts, each a text or a table.
pub(crate) fn read(value: &Value) -> Result<View, String> {
    let view = match value {
        Value::Array(parts) => View(parts.iter().map(part).collect::<Result<_, _>>()?),
        // An empty table.
        Value::Object(map) if map.is_empty() => View::default(),
        one => View(vec![part(one)?]),
    };
    if view.size() > MAX_VIEW {
        return Err(format!("a view can have {} KB. Show a part of it", MAX_VIEW / 1024));
    }
    Ok(view)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    text: String,
    style: Option<String>,
    back: Option<String>,
    link: Option<String>,
    #[serde(default = "yes")]
    wrap: bool,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Spans {
    line: Vec<Value>,
    #[serde(default = "yes")]
    wrap: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Markdown {
    markdown: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Code {
    code: String,
    #[serde(default)]
    language: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fields {
    fields: Vec<(Value, Value)>,
    title: Option<String>,
    back: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plot {
    chart: ChartKind,
    series: Vec<(String, Values)>,
    x: Option<String>,
    y: Option<String>,
    height: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Notice {
    banner: Mood,
    title: String,
    #[serde(default)]
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Draw {
    draw: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DrawText {
    x: usize,
    y: usize,
    text: String,
    style: Option<String>,
    back: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DrawBox {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    style: Option<String>,
    back: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DrawRect {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    #[serde(rename = "char", default)]
    fill: Option<String>,
    style: Option<String>,
    back: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DrawButton {
    x: usize,
    y: usize,
    label: String,
    style: Option<String>,
    back: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Values {
    One(f64),
    List(Vec<f64>),
    Points(Vec<(f64, f64)>),
}

fn part(value: &Value) -> Result<Block, String> {
    let has = |key| value.get(key).is_some();
    // Before a text, as it has one, too.
    if has("banner") {
        let Notice { banner: mood, title, text } = take("banner", value)?;
        return Ok(Block::Banner { mood, title, text });
    }
    if has("draw") {
        return draw(value);
    }
    if value.is_string() || value.is_number() || has("text") {
        let text = text(value)?;
        let style = style(&text)?;
        let lines = text.text.split('\n').map(|line| Line(vec![span(line, style, text.link.as_deref())])).collect();
        return Ok(Block::Lines { lines, wraps: text.wrap });
    }
    if has("line") {
        let Spans { line: spans, wrap } = take("line", value)?;
        return Ok(Block::Lines { lines: vec![line(&Value::Array(spans))?], wraps: wrap });
    }
    if has("markdown") {
        return Ok(Block::Markdown(take::<Markdown>("markdown", value)?.markdown));
    }
    if has("code") {
        let Code { code, language } = take("code", value)?;
        return Ok(Block::Code { language, text: code });
    }
    if has("fields") {
        let Fields { fields, title, back } = take("fields", value)?;
        let rows = fields.iter().map(|(label, value)| Ok(Field { label: line(label)?, value: line(value)? })).collect::<Result<_, String>>()?;
        let title = title.map(|title| Line::styled(title, Style::STRONG));
        return Ok(Block::Fields { title, back: back.as_deref().map_or(Ok(Color::Default), color)?, rows });
    }
    if has("chart") {
        let Plot { chart, series, x, y, height } = take("chart", value)?;
        let series = series.into_iter().map(|(name, values)| {
            let points = match values {
                Values::One(value) => vec![(1.0, value)],
                Values::List(list) => list.into_iter().zip(1..).map(|(y, x)| (f64::from(x), y)).collect(),
                Values::Points(points) => points,
            };
            Series::new(name, points)
        });
        let chart = Chart::new(chart, series.collect())?;
        return Ok(Block::Chart(Chart { x: x.unwrap_or_default(), y: y.unwrap_or_default(), height: height.unwrap_or(chart.height).clamp(4, 60), ..chart }));
    }
    Err(format!("a part of a view is a text, or a table with text, line, markdown, code, fields, chart, banner or draw, not {value}. See {GUIDE_PATH}"))
}

fn take<T: DeserializeOwned>(what: &str, value: &Value) -> Result<T, String> {
    T::deserialize(value).map_err(|error| format!("{what}: {error}. See {GUIDE_PATH}"))
}

fn text(value: &Value) -> Result<Text, String> {
    let plain = |text| Text { text, style: None, back: None, link: None, wrap: true };
    match value {
        Value::String(text) => Ok(plain(text.clone())),
        Value::Number(number) => Ok(plain(number.to_string())),
        table => take("text", table),
    }
}

/// A text, or a list of them.
fn line(value: &Value) -> Result<Line, String> {
    let one = |value| {
        let text = text(value)?;
        Ok(span(&text.text, style(&text)?, text.link.as_deref()))
    };
    match value {
        Value::Array(spans) => Ok(Line(spans.iter().map(one).collect::<Result<_, String>>()?)),
        value => Ok(Line(vec![one(value)?])),
    }
}

fn span(text: &str, style: Style, link: Option<&str>) -> Span {
    let span = Span::new(text, style);
    // Nothing else, such as a file or a program, opens with a click.
    match link.filter(|link| link.starts_with("https://") || link.starts_with("http://")) {
        Some(link) => span.link(link),
        None => span,
    }
}

fn style(text: &Text) -> Result<Style, String> {
    style_of(text.style.as_deref(), text.back.as_deref())
}

fn style_of(style: Option<&str>, back: Option<&str>) -> Result<Style, String> {
    let mut style = match style {
        None | Some("plain") => Style::PLAIN,
        Some("dim") => Style::DIM,
        Some("good") => Style::GOOD,
        Some("warn") => Style::WARN,
        Some("bad") => Style::BAD,
        Some("accent") => Style::ACCENT,
        Some("strong") => Style::STRONG,
        Some("selected") => Style::SELECTED,
        Some(other) => Style::of(color(other).map_err(|_| {
            format!("style is plain, dim, good, warn, bad, accent, strong, selected or a color like \"#a277d6\", not `{other}`")
        })?),
    };
    if let Some(back) = back {
        style.back = color(back)?;
    }
    Ok(style)
}

fn color(text: &str) -> Result<Color, String> {
    text.starts_with('#').then(|| parse_color(text)).flatten().ok_or_else(|| format!("`{text}` is not a color like \"#a277d6\""))
}

/// A free-form grid for a script to draw in: text, boxes, filled rects and buttons
/// at a column and row (from 1, at the top-left), in any colour. It becomes lines
/// of styled spans that never wrap, so the front end draws it as given, cut at the
/// width there is. Its size is what the parts ask for.
fn draw(value: &Value) -> Result<Block, String> {
    let Draw { draw: ops } = take("draw", value)?;
    if ops.is_empty() {
        return Err(format!("draw needs at least one of text, box, rect or button. See {GUIDE_PATH}"));
    }
    // (character, style) per cell, grown as parts reach further.
    let mut cells: Vec<Vec<(char, Style)>> = Vec::new();
    let put = |cells: &mut Vec<Vec<(char, Style)>>, x: usize, y: usize, ch: char, style: Style| {
        while cells.len() < y {
            cells.push(Vec::new());
        }
        let row = &mut cells[y - 1];
        while row.len() < x {
            row.push((' ', Style::PLAIN));
        }
        row[x - 1] = (ch, style);
    };
    let at = |x: usize, y: usize| -> Result<(), String> {
        (x > 0 && y > 0).then_some(()).ok_or_else(|| format!("draw: x and y start at 1. See {GUIDE_PATH}"))
    };
    let size = |w: usize, h: usize, least: usize| -> Result<(), String> {
        (w >= least && h >= least).then_some(()).ok_or_else(|| format!("draw: w and h are at least {least}. See {GUIDE_PATH}"))
    };
    for op in &ops {
        if op.get("text").is_some() {
            let op = take::<DrawText>("draw text", &op["text"])?;
            at(op.x, op.y)?;
            let style = style_of(op.style.as_deref(), op.back.as_deref())?;
            for (i, ch) in op.text.chars().enumerate() {
                put(&mut cells, op.x + i, op.y, ch, style);
            }
        } else if op.get("box").is_some() {
            let op = take::<DrawBox>("draw box", &op["box"])?;
            at(op.x, op.y)?;
            size(op.w, op.h, 2)?;
            let style = style_of(op.style.as_deref(), op.back.as_deref())?;
            for x in op.x..op.x + op.w {
                put(&mut cells, x, op.y, '─', style);
                put(&mut cells, x, op.y + op.h - 1, '─', style);
            }
            for y in op.y..op.y + op.h {
                put(&mut cells, op.x, y, '│', style);
                put(&mut cells, op.x + op.w - 1, y, '│', style);
            }
            put(&mut cells, op.x, op.y, '┌', style);
            put(&mut cells, op.x + op.w - 1, op.y, '┐', style);
            put(&mut cells, op.x, op.y + op.h - 1, '└', style);
            put(&mut cells, op.x + op.w - 1, op.y + op.h - 1, '┘', style);
        } else if op.get("rect").is_some() {
            let op = take::<DrawRect>("draw rect", &op["rect"])?;
            at(op.x, op.y)?;
            size(op.w, op.h, 1)?;
            let style = style_of(op.style.as_deref(), op.back.as_deref())?;
            let fill = op.fill.as_deref().and_then(|fill| fill.chars().next()).unwrap_or('█');
            for y in op.y..op.y + op.h {
                for x in op.x..op.x + op.w {
                    put(&mut cells, x, y, fill, style);
                }
            }
        } else if op.get("button").is_some() {
            let op = take::<DrawButton>("draw button", &op["button"])?;
            at(op.x, op.y)?;
            let style = if op.style.is_none() && op.back.is_none() {
                Style::SELECTED
            } else {
                style_of(op.style.as_deref(), op.back.as_deref())?
            };
            for (i, ch) in format!(" {} ", op.label).chars().enumerate() {
                put(&mut cells, op.x + i, op.y, ch, style);
            }
        } else {
            return Err(format!("a draw part is text, box, rect or button, not {op}. See {GUIDE_PATH}"));
        }
    }
    // Neighbouring cells of one style become one span.
    let lines = cells.iter().map(|row| {
        let mut spans: Vec<Span> = Vec::new();
        for (ch, style) in row {
            match spans.last_mut() {
                Some(Span { content: Content::Text(text), style: last, .. }) if *last == *style => text.push(*ch),
                _ => spans.push(Span::new(ch.to_string(), *style)),
            }
        }
        Line(spans)
    }).collect();
    Ok(Block::Lines { lines, wraps: false })
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn views_are_read_as_scripts_write_them() {
        let view = read(&json!([
            "a\nb",
            {"text": "c", "style": "dim", "wrap": false},
            {"line": ["x ", {"text": "y", "style": "#0a141e", "link": "file:///etc"}]},
            {"code": "ls", "language": "sh"},
            {"fields": [["File", "a.rs"], ["Risk", {"text": "high", "style": "bad"}]], "title": "T"},
        ])).unwrap();
        let expected = View::from("a\nb")
            .and(View::drawing(vec![Line::styled("c", Style::DIM)]))
            .and(Line(vec!["x ".into(), Span::new("y", Style::of(Color::Rgb(10, 20, 30)))]))
            .and(View::code("sh", "ls"))
            .and(View::card(Some(Line::styled("T", Style::STRONG)), Color::Default, vec![
                Field::new("File", "a.rs"),
                Field::new("Risk", Span::new("high", Style::BAD)),
            ]));
        assert_eq!(view, expected);
        assert_eq!(read(&json!({"markdown": "**x**"})).unwrap(), View::markdown("**x**"));
        assert_eq!(read(&json!({})).unwrap(), View::default());
    }

    #[test]
    fn mistakes_say_what_is_wrong() {
        let error = |value| read(&value).unwrap_err();
        assert!(error(json!({"txet": "a"})).contains("markdown, code, fields, chart, banner or draw"));
        assert!(error(json!({"code": "a", "lang": "sh"})).contains("lang"));
        assert!(error(json!({"text": "a", "style": "pink"})).contains("`pink`"));
        assert!(error(json!({"banner": "great", "title": "x"})).contains("great"));
        assert!(error(json!({"chart": "pie", "series": []})).contains("pie"));
        assert!(error(json!({"chart": "line", "series": []})).contains("no values"));
        assert!(error(json!("x".repeat(MAX_VIEW))).contains("256 KB"));
    }

    #[test]
    fn a_draw_is_a_grid_of_styled_cells() {
        let view = read(&json!({"draw": [
            {"box": {"x": 1, "y": 1, "w": 5, "h": 3, "style": "accent"}},
            {"text": {"x": 2, "y": 2, "text": "hi", "style": "#0a141e", "back": "#ff0000"}},
            {"rect": {"x": 7, "y": 2, "w": 2, "h": 1, "char": "█", "back": "#00ff00"}},
            {"button": {"x": 2, "y": 4, "label": "go"}},
        ]})).unwrap();
        let hi = Style { color: Color::Rgb(10, 20, 30), back: Color::Rgb(255, 0, 0), ..Style::PLAIN };
        let rect = Style { back: Color::Rgb(0, 255, 0), ..Style::PLAIN };
        assert_eq!(view, View::drawing(vec![
            Line(vec![Span::new("┌───┐", Style::ACCENT)]),
            Line(vec![
                Span::new("│", Style::ACCENT), Span::new("hi", hi), Span::new(" ", Style::PLAIN),
                Span::new("│", Style::ACCENT), Span::new(" ", Style::PLAIN), Span::new("██", rect),
            ]),
            Line(vec![Span::new("└───┘", Style::ACCENT)]),
            Line(vec![Span::new(" ", Style::PLAIN), Span::new(" go ", Style::SELECTED)]),
        ]));
    }

    #[test]
    fn a_draw_says_what_is_wrong() {
        let error = |value| read(&value).unwrap_err();
        assert!(error(json!({"draw": [{"text": {"x": 0, "y": 1, "text": "a"}}]})).contains("start at 1"));
        assert!(error(json!({"draw": [{"box": {"x": 1, "y": 1, "w": 1, "h": 3}}]})).contains("at least 2"));
        assert!(error(json!({"draw": [{"circle": {"x": 1, "y": 1}}]})).contains("text, box, rect or button"));
        assert!(error(json!({"draw": []})).contains("at least one"));
    }

    #[test]
    fn a_series_is_a_number_a_list_or_points() {
        let read = |values| match read(&json!({"chart": "line", "series": [["a", values]], "height": 1})).unwrap().0.remove(0) {
            Block::Chart(chart) => (chart.series[0].points.clone(), chart.height),
            other => panic!("{other:?}"),
        };
        assert_eq!(read(json!(5)), (vec![(1.0, 5.0)], 4));
        assert_eq!(read(json!([5, 6.5])).0, [(1.0, 5.0), (2.0, 6.5)]);
        assert_eq!(read(json!([[0, 1], [10, 2]])).0, [(0.0, 1.0), (10.0, 2.0)]);
    }

    #[test]
    fn keys_have_names() {
        let press = |key| Press { shift: true, ..Press::from(key) };
        let names = [press(Key::Char('A')), press(Key::Char(' ')), press(Key::BackTab), press(Key::PageUp), Press { ctrl: true, ..Key::Char('x').into() }, Key::F(5).into()].map(name);
        assert_eq!(names, ["A", "shift+space", "shift+tab", "shift+pageup", "ctrl+x", "f5"]);
    }
}
