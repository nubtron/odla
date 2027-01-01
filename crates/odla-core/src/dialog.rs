//! Dialogs: an extension shows whatever [`View`] it likes and gets all keys, for
//! as long as it holds a [`Dialog`]. The parts below are for what many need; they
//! are ordinary values, and an extension can have others of its own.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::{OwnedMutexGuard, watch};
use unicode_width::UnicodeWidthChar;

use crate::extension::{Held, Host, hold};
use crate::view::{Line, Span, Style, View};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Esc,
    Tab,
    BackTab,
    Backspace,
    Delete,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    F(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Press {
    pub key: Key,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl From<Key> for Press {
    fn from(key: Key) -> Self {
        Self { key, ctrl: false, alt: false, shift: false }
    }
}

/// The columns and rows a dialog may use. More is cut off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Area {
    pub width: usize,
    pub height: usize,
}

/// What a front end last drew of a dialog, as [`Input::Shown`] tells it: the
/// plain lines, as drawn, and what did not fit. Styles are not in it, so it
/// is the text a model can check alignment on, not a picture of it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Shown {
    pub lines: Vec<String>,
    /// How many of `lines` the first part of the view takes, such as a title that wraps.
    pub head: usize,
    /// Rows of the view left out where the dialog is too short, not counting
    /// the row that says how many are left out.
    pub clipped_rows: usize,
    /// Lines cut at the right edge because they do not wrap.
    pub clipped_cols: usize,
}

/// A mouse button, for [`MouseKind::Down`], [`MouseKind::Up`] and [`MouseKind::Drag`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
}

/// What an [`Input::Mouse`] is. `Drag` is motion with a button held, `Move`
/// motion with none: together they give the pointer's position at every
/// step, which is what hover and dragging are drawn from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseKind {
    Down(MouseButton),
    Up(MouseButton),
    Drag(MouseButton),
    Move,
    ScrollUp,
    ScrollDown,
    ScrollLeft,
    ScrollRight,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    Key(Press),
    Paste(String),
    /// The mouse at (`x`, `y`): 0-based columns and rows from the top-left
    /// of the dialog as drawn, the front end's title line included where it
    /// adds one. A front end without a mouse never sends it, and one that
    /// has a mouse sends nothing for it outside the dialog as drawn.
    Mouse { kind: MouseKind, x: usize, y: usize },
    /// What the front end last drew, see [`Shown`]. The host keeps it for
    /// [`Dialog::shown`] and never delivers it as the next input.
    Shown(Shown),
    /// A PNG of the dialog as it is now, for [`Step::Picture`]. Not delivered as the
    /// next input either.
    Picture(Vec<u8>),
    /// There is another [`Dialog::area`] now, so show another view if that matters.
    Resize(Area),
    /// There is nobody to ask, or the front end is gone. Nothing follows.
    Closed,
    /// The user closed it with Ctrl+C, without answering. Nothing follows.
    Cancelled,
}

/// Why a human needs to answer. Only the kind, never the text, is shared with peers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitReason {
    Approval,
    Trust,
    Question,
    #[serde(other)]
    Dialog,
}

/// What a front end is told of a dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Say how large it can be, with [`Input::Resize`], or that it is
    /// [`Input::Closed`] where there is nobody to ask, or [`Input::Cancelled`]
    /// where the user closed it with Ctrl+C.
    Open,
    Show(View),
    /// Send an [`Input::Picture`], from a front end that can.
    Picture,
    /// The user may put this one aside, with `Command::ParkDialog`, and go on
    /// at the prompt meanwhile.
    Parkable,
    /// The user did that, or with `false` came back to it.
    Parked(bool),
    Close,
}

/// One that is open, from [`Host::dialog`]. Dropping it closes it.
pub struct Dialog {
    host: Host,
    id: u64,
    area: Area,
    inputs: UnboundedReceiver<Input>,
    /// The last [`Input::Shown`] a front end reported, kept by the host.
    last_shown: watch::Receiver<Option<Shown>>,
    /// How the front end ended it: [`Input::Closed`] or [`Input::Cancelled`].
    ended: Option<Input>,
    _held: Held,
}

impl Dialog {
    /// `None` when there is nobody to ask. A dialog the user closed with
    /// Ctrl+C before it was drawn is returned already ended, so that the
    /// two are told apart: [`Self::closed_by_user`] is then true and
    /// [`Self::next`] is [`Input::Cancelled`].
    pub(crate) async fn open(host: &Host, reason: WaitReason) -> Option<Self> {
        let held = hold();
        let turn = InFront::wait(host).await;
        let (id, inputs, last_shown) = host.open_dialog(turn, held.call());
        let mut dialog = Self { host: host.clone(), id, area: Area::default(), inputs, last_shown, ended: None, _held: held };
        loop {
            match dialog.next().await {
                Input::Resize(_) => {
                    host.dialog_ready(id, reason);
                    return Some(dialog);
                }
                Input::Closed => return None,
                Input::Cancelled => return Some(dialog),
                // It cannot be about what is not there yet.
                Input::Key(_) | Input::Paste(_) | Input::Mouse { .. } | Input::Shown(_) | Input::Picture(_) => {}
            }
        }
    }

    pub fn area(&self) -> Area {
        self.area
    }

    /// Whether the user closed this dialog with Ctrl+C, before or after it
    /// was drawn, as [`Input::Cancelled`] tells [`Self::next`]. False where
    /// there is nobody to ask, or while it is still open.
    pub fn closed_by_user(&self) -> bool {
        self.ended == Some(Input::Cancelled)
    }

    /// What a front end last drew of this dialog, as it was drawn. `None`
    /// until a front end has reported one: a front end that draws no
    /// dialog may never do so.
    pub fn shown(&self) -> Option<Shown> {
        self.last_shown.borrow().clone()
    }

    /// A PNG of this dialog as it is now, title included. `None` where the front end
    /// makes none.
    pub async fn picture(&self) -> Option<Vec<u8>> {
        let picture = self.host.dialog_picture(self.id)?;
        tokio::time::timeout(Duration::from_secs(2), picture).await.ok()?.ok()
    }

    /// Let the user put this aside and write to the model meanwhile. The call then
    /// no longer keeps the model waiting, and another dialog can open.
    pub fn let_park(&self) {
        self.host.step(self.id, Step::Parkable);
    }

    /// Show this instead of what was there.
    pub fn show(&self, view: impl Into<View>) {
        if self.ended.is_none() {
            self.host.step(self.id, Step::Show(view.into()));
        }
    }

    /// What the user does next. This can be one branch of a `select!`, so that a
    /// dialog also changes with something else. Once the front end ends it,
    /// this stays [`Input::Closed`] or [`Input::Cancelled`], as it ended.
    pub async fn next(&mut self) -> Input {
        if let Some(ended) = &self.ended {
            return ended.clone();
        }
        let input = self.inputs.recv().await.unwrap_or(Input::Closed);
        match &input {
            Input::Resize(area) => self.area = *area,
            Input::Closed | Input::Cancelled => self.ended = Some(input.clone()),
            _ => {}
        }
        input
    }
}

impl Drop for Dialog {
    fn drop(&mut self) {
        self.host.close_dialog(self.id);
    }
}

/// Held for a dialog in front: the next one waits for this, and so does the model
/// for the call. One that is parked has none.
pub(crate) struct InFront {
    _asking: Asking,
    _lock: OwnedMutexGuard<()>,
}

impl InFront {
    pub async fn wait(host: &Host) -> Self {
        let asking = Asking::new(host.asking());
        Self { _asking: asking, _lock: host.dialog_turn().lock_owned().await }
    }

    /// `None` while another dialog is in front.
    pub fn now(host: &Host) -> Option<Self> {
        let lock = host.dialog_turn().try_lock_owned().ok()?;
        Some(Self { _asking: Asking::new(host.asking()), _lock: lock })
    }
}

/// Counts a dialog that is in front or waits for its turn.
struct Asking(watch::Sender<usize>);

impl Asking {
    fn new(count: watch::Sender<usize>) -> Self {
        count.send_modify(|count| *count += 1);
        Self(count)
    }
}

impl Drop for Asking {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

/// Things to choose one from: buttons next to each other, or a list.
#[derive(Clone, Debug)]
pub struct Choices {
    labels: Vec<String>,
    /// What chooses one at once.
    keys: Vec<Option<char>>,
    at: usize,
    row: bool,
}

impl Choices {
    pub fn buttons<T: Into<String>>(labels: impl IntoIterator<Item = T>) -> Self {
        Self::new(labels, true)
    }

    pub fn list<T: Into<String>>(labels: impl IntoIterator<Item = T>) -> Self {
        Self::new(labels, false)
    }

    fn new<T: Into<String>>(labels: impl IntoIterator<Item = T>, row: bool) -> Self {
        let labels: Vec<String> = labels.into_iter().map(Into::into).collect();
        Self { keys: vec![None; labels.len()], labels, at: 0, row }
    }

    /// Let each letter of `keys` choose the one at the same place.
    pub fn keys(mut self, keys: &str) -> Self {
        for (slot, key) in self.keys.iter_mut().zip(keys.chars()) {
            *slot = Some(key);
        }
        self
    }

    /// Select this one at first, not the first.
    pub fn at(mut self, at: usize) -> Self {
        self.at = at.min(self.labels.len().saturating_sub(1));
        self
    }

    pub fn selected(&self) -> usize {
        self.at
    }

    /// The index of what `press` chooses, if it does.
    pub fn key(&mut self, press: Press) -> Option<usize> {
        if press.ctrl || press.alt || self.labels.is_empty() {
            return None;
        }
        match press.key {
            Key::Left | Key::Up | Key::BackTab => self.at = self.at.saturating_sub(1),
            Key::Right | Key::Down | Key::Tab => self.at = (self.at + 1).min(self.labels.len() - 1),
            Key::Enter => return Some(self.at),
            Key::Char(key) => return self.keys.iter().position(|one| *one == Some(key)),
            _ => {}
        }
        None
    }

    pub fn view(&self) -> View {
        self.view_within(usize::MAX)
    }

    /// The same, but of a list at most `rows`, around the selected one.
    pub fn view_within(&self, rows: usize) -> View {
        let label = |at: usize| {
            let key = self.keys[at].map(|key| format!(" ({key})")).unwrap_or_default();
            let text = if self.row { format!("[ {}{key} ]", self.labels[at]) } else { format!("  {}{key}", self.labels[at]) };
            Span::new(text, if at == self.at { Style::SELECTED } else { Style::PLAIN })
        };
        let count = self.labels.len();
        if self.row {
            let all = 0..count;
            let spans = all.flat_map(|at| [label(at), " ".into()]).collect();
            return Line(spans).into();
        }
        if count <= rows {
            return View::drawing((0..count).map(|at| Line(vec![label(at)])).collect());
        }
        // One row says where this is.
        let rows = rows.saturating_sub(1).max(1);
        let first = self.at.saturating_sub(rows / 2).min(count - rows);
        let mut lines: Vec<Line> = (first..first + rows).map(|at| Line(vec![label(at)])).collect();
        lines.push(Line::styled(format!("  {} of {count}", self.at + 1), Style::DIM));
        View::drawing(lines)
    }
}

/// One line to type in.
#[derive(Clone, Debug, Default)]
pub struct TextField {
    text: Vec<char>,
    at: usize,
}

impl TextField {
    pub fn text(&self) -> String {
        self.text.iter().collect()
    }

    pub fn paste(&mut self, text: &str) {
        for c in text.chars() {
            self.text.insert(self.at, if c.is_control() { ' ' } else { c });
            self.at += 1;
        }
    }

    /// Whether `press` is for this. Enter, Tab and the like are not.
    pub fn key(&mut self, press: Press) -> bool {
        if press.ctrl || press.alt {
            return false;
        }
        match press.key {
            Key::Char(c) => self.paste(c.encode_utf8(&mut [0; 4])),
            Key::Backspace if self.at > 0 => {
                self.at -= 1;
                self.text.remove(self.at);
            }
            Key::Delete if self.at < self.text.len() => drop(self.text.remove(self.at)),
            Key::Backspace | Key::Delete => {}
            Key::Left => self.at = self.at.saturating_sub(1),
            Key::Right => self.at = (self.at + 1).min(self.text.len()),
            Key::Home => self.at = 0,
            Key::End => self.at = self.text.len(),
            _ => return false,
        }
        true
    }

    /// The text after `label`, with the cursor.
    pub fn view(&self, label: &str) -> View {
        let part = |range: std::ops::Range<usize>| self.text[range].iter().collect::<String>();
        let after = (self.at + 1).min(self.text.len());
        let under = if self.at < self.text.len() { part(self.at..after) } else { " ".into() };
        Line(vec![Span::new(label, Style::ACCENT), part(0..self.at).into(), Span::new(under, Style::SELECTED), part(after..self.text.len()).into()]).into()
    }
}

/// The columns that `text` takes.
pub fn width(text: &str) -> usize {
    text.chars().map(|c| c.width().unwrap_or(0)).sum()
}

/// A grid to draw on, such as for a diagram. What is outside of it is left out.
pub struct Canvas {
    width: usize,
    /// `None` is the second half of a wide character.
    rows: Vec<Vec<Option<(char, Style)>>>,
}

impl Canvas {
    pub fn new(width: usize, height: usize) -> Self {
        Self { width, rows: vec![vec![Some((' ', Style::PLAIN)); width]; height] }
    }

    pub fn text(&mut self, mut x: usize, y: usize, text: &str, style: Style) {
        let Some(row) = self.rows.get_mut(y) else { return };
        for c in text.chars() {
            let wide = c.width().unwrap_or(0);
            if wide == 0 {
                continue;
            }
            if x + wide > self.width {
                return;
            }
            // Half of what was there cannot stay.
            if row[x].is_none() {
                row[x - 1] = Some((' ', Style::PLAIN));
            }
            if x + wide < self.width && row[x + wide].is_none() {
                row[x + wide] = Some((' ', Style::PLAIN));
            }
            row[x] = Some((c, style));
            if wide == 2 {
                row[x + 1] = None;
            }
            x += wide;
        }
    }

    /// A box with these outer sizes, 2 or more each.
    pub fn rect(&mut self, x: usize, y: usize, width: usize, height: usize, style: Style) {
        if width < 2 || height < 2 {
            return;
        }
        let line = "─".repeat(width - 2);
        self.text(x, y, &format!("┌{line}┐"), style);
        self.text(x, y + height - 1, &format!("└{line}┘"), style);
        for y in y + 1..y + height - 1 {
            self.text(x, y, "│", style);
            self.text(x + width - 1, y, "│", style);
        }
    }

    /// An arrow to the right, over `length` columns.
    pub fn arrow(&mut self, x: usize, y: usize, length: usize, style: Style) {
        if length > 0 {
            self.text(x, y, &format!("{}▶", "─".repeat(length - 1)), style);
        }
    }

    pub fn view(self) -> View {
        let line = |row: Vec<Option<(char, Style)>>| {
            let mut spans: Vec<(String, Style)> = Vec::new();
            for (c, style) in row.into_iter().flatten() {
                match spans.last_mut() {
                    Some((text, last)) if *last == style => text.push(c),
                    _ => spans.push((c.into(), style)),
                }
            }
            Line(spans.into_iter().map(|(text, style)| Span::new(text, style)).collect())
        };
        View::drawing(self.rows.into_iter().map(line).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::{Block, Content};

    fn text(view: &View) -> Vec<String> {
        let [Block::Lines { lines, .. }] = &view.0[..] else { panic!("{view:?}") };
        let text = |span: &Span| if let Content::Text(text) = &span.content { text.clone() } else { String::new() };
        lines.iter().map(|line| line.0.iter().map(text).collect()).collect()
    }

    #[test]
    fn choices_go_by_arrows_and_letters() {
        let mut choices = Choices::buttons(["Allow", "Deny"]).keys("yn").at(1);
        assert_eq!(text(&choices.view()), ["[ Allow (y) ] [ Deny (n) ] "]);
        assert_eq!(choices.key(Key::Enter.into()), Some(1));
        assert_eq!(choices.key(Key::Right.into()), None);
        assert_eq!(choices.key(Key::Left.into()), None);
        assert_eq!((choices.selected(), choices.key(Key::Char('n').into())), (0, Some(1)));
        assert_eq!(choices.key(Press { ctrl: true, ..Key::Char('y').into() }), None);
        assert_eq!(text(&Choices::list(["a", "b"]).view()), ["  a", "  b"]);
    }

    #[test]
    fn a_field_edits_where_the_cursor_is() {
        let mut field = TextField::default();
        field.paste("né\nw");
        for key in [Key::Left, Key::Backspace, Key::Char('x'), Key::Home, Key::Delete] {
            assert!(field.key(key.into()));
        }
        assert_eq!(field.text(), "éxw");
        assert!(!field.key(Key::Enter.into()));
        assert_eq!(text(&field.view("> ")), ["> éxw"]);
    }

    #[test]
    fn a_canvas_leaves_out_what_does_not_fit() {
        let mut canvas = Canvas::new(8, 3);
        canvas.rect(0, 0, 5, 3, Style::DIM);
        canvas.text(1, 1, "日本", Style::STRONG);
        canvas.text(2, 1, "x", Style::STRONG);
        canvas.arrow(5, 1, 9, Style::PLAIN);
        canvas.text(0, 9, "far", Style::PLAIN);
        // The first character lost its half, and the right side of the box is under the second.
        assert_eq!(text(&canvas.view()), ["┌───┐   ", "│ x本───", "└───┘   "]);
        assert_eq!(width("a日"), 3);
    }
}
