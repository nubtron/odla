//! Keeps pull requests to the repositories that the user named, and asks about
//! others. New repositories and forks are out of the question. A pull request
//! goes through a tool, where it is clear what it is for.

mod policy;

use std::collections::BTreeSet;
use std::process::Stdio;
use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::process::Command;

use super::{Decision, Extension, Host, Loader};
use crate::dialog::{self, Canvas, Choices, Dialog, Input, Key, TextField, WaitReason};
use crate::message::ToolCall;
use crate::tools::{Tool, ToolCtx, ToolOutput, ToolSpec, parse, argument};
use crate::view::{Line, Span, Style, View};
use policy::{Attempt, attempt, repository};

pub const NAME: &str = "pr-guard";
const TOOL: &str = "create_pull_request";
/// Rows of the dialog that are not the text of the pull request.
const OTHER_ROWS: usize = 12;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// There is no guard without it.
    allowed: Option<Names>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Names {
    Some(Vec<String>),
    /// An empty table in Lua, which could be either.
    None {},
}

struct Guard {
    /// Why there is none, if so: then nothing is allowed, and nobody asked.
    allowed: Result<BTreeSet<String>, String>,
}

/// With settings that are wrong, this stays on and refuses all.
pub fn load(loader: &Loader) -> anyhow::Result<Option<Arc<dyn Extension>>> {
    let allowed = match loader.settings::<Settings>() {
        Ok(Settings { allowed: None }) => return Ok(None),
        Ok(Settings { allowed: Some(Names::None {}) }) => Ok(BTreeSet::new()),
        Ok(Settings { allowed: Some(Names::Some(names)) }) => names
            .iter()
            .map(|name| repository(name).ok_or_else(|| format!("`{name}` is not owner/repository")))
            .collect(),
        Err(error) => Err(format!("{error:#}")),
    };
    Ok(Some(Arc::new(Guard { allowed })))
}

#[async_trait]
impl Extension for Guard {
    fn name(&self) -> &'static str {
        NAME
    }

    fn tools(&self, _: &Host) -> Vec<Arc<dyn Tool>> {
        vec![Arc::new(Create(self.allowed.clone().unwrap_or_default()))]
    }

    fn session_start(&self, _: &str, _: &std::path::Path, host: &Host) {
        if let Err(error) = &self.allowed {
            host.note(format!("No pull requests can be opened until init.lua is right: {error}"));
        }
    }

    async fn tool_call(&self, call: &ToolCall, tool: Option<&dyn Tool>, host: &Host) -> Decision {
        let to = match attempt(call, tool.map_or(&[], Tool::shell_arguments)) {
            None => return Decision::Allow,
            Some(Attempt::Repository) => return Decision::Block("The user does not allow new repositories or forks. Do not try another way.".into()),
            Some(Attempt::Command) => return Decision::Block(format!("Pull requests are opened only with the tool {TOOL}.")),
            Some(Attempt::Tool(to)) => to,
        };
        let allowed = match &self.allowed {
            Ok(allowed) => allowed,
            Err(error) => return Decision::Block(format!("No pull requests can be opened, as the user's init.lua is wrong: {error}")),
        };
        let Some(to) = to else { return Decision::Block("It is not clear which repository this pull request is for.".into()) };
        if allowed.contains(&to) {
            return Decision::Allow;
        }
        let Some(dialog) = host.dialog_for(WaitReason::Approval).await else {
            return Decision::Block(format!("The user allows no pull requests to {to}, and is not there to ask."));
        };
        // The arguments of an MCP tool are one level down.
        let arguments = &call.function.arguments;
        let arguments = arguments.get("arguments").and_then(Value::as_object).unwrap_or(arguments);
        match ask(dialog, &to, arguments).await {
            Outcome::Allow => Decision::Allow,
            Outcome::Refused(why) if why.trim().is_empty() => Decision::Block(format!("The user refused this pull request to {to}. Do not try another way.")),
            Outcome::Refused(why) => Decision::Block(format!("The user refused this pull request to {to}: {}", why.trim())),
            // Closed without answering is not a refusal: the user may not
            // have seen it, and may still allow it when asked again.
            Outcome::Cancelled => Decision::Block(format!("The user closed the ask about a pull request to {to} with Ctrl+C, without allowing it, so it is not opened.")),
            Outcome::Closed => Decision::Block(format!("The user allows no pull requests to {to}, and is not there to ask.")),
        }
    }
}

/// What asking about a pull request came to.
enum Outcome {
    Allow,
    /// Why not, empty where the user gave none.
    Refused(String),
    /// The user closed the ask with Ctrl+C, without answering.
    Cancelled,
    /// The front end is gone, so there was nobody to ask.
    Closed,
}

/// Show what would be opened where.
async fn ask(mut dialog: Dialog, to: &str, arguments: &Map<String, Value>) -> Outcome {
    let text = |key: &str| arguments.get(key).and_then(Value::as_str).unwrap_or_default();
    let mut buttons = Choices::buttons(["Deny", "Deny and say why", "Allow once"]).keys("nwy");
    let mut why: Option<TextField> = None;
    let mut first = 0;
    loop {
        let area = dialog.area();
        let rows: Vec<&str> = text("body").lines().collect();
        let room = area.height.saturating_sub(OTHER_ROWS).max(1);
        first = first.min(rows.len().saturating_sub(room));
        let shown = &rows[first..rows.len().min(first + room)];
        let mut view = View::from(Line::styled("A pull request to a repository that is not in your list", Style::WARN))
            .and(diagram(text("head"), to, text("base"), area.width))
            .and(Line::styled(text("title"), Style::STRONG))
            .and(View::drawing(shown.iter().map(|row| Line::styled(*row, Style::DIM)).collect()));
        if rows.len() > room {
            view = view.and(Line::styled(format!("Lines {}-{} of {} · PgUp/PgDn", first + 1, first + shown.len(), rows.len()), Style::DIM));
        }
        dialog.show(view.and("").and(match &why {
            Some(field) => field.view("Why not? ").and(Line::styled("Enter tells the model · Esc goes back", Style::DIM)),
            None => buttons.view().and(Line::styled("←/→ choose · Enter confirms · Esc denies", Style::DIM)),
        }));
        let press = match dialog.next().await {
            Input::Key(press) => press,
            Input::Paste(text) => {
                if let Some(field) = &mut why {
                    field.paste(&text);
                }
                continue;
            }
            Input::Resize(_) | Input::Mouse { .. } | Input::Shown(_) | Input::Picture(_) => continue,
            Input::Cancelled => return Outcome::Cancelled,
            Input::Closed => return Outcome::Closed,
        };
        match press.key {
            Key::PageUp => first = first.saturating_sub(room),
            Key::PageDown => first += room,
            Key::Esc if why.take().is_some() => {}
            Key::Esc => return Outcome::Refused(String::new()),
            _ => match &mut why {
                Some(field) if press.key == Key::Enter => return Outcome::Refused(field.text()),
                Some(field) => drop(field.key(press)),
                None => match buttons.key(press) {
                    Some(0) => return Outcome::Refused(String::new()),
                    Some(1) => why = Some(TextField::default()),
                    Some(_) => return Outcome::Allow,
                    None => {}
                },
            },
        }
    }
}

/// From the branch to the repository, or as a line where that is too wide.
fn diagram(head: &str, to: &str, base: &str, width: usize) -> View {
    let below = format!("into {}", if base.is_empty() { "its default branch" } else { base });
    let (left, right) = (dialog::width(head) + 4, dialog::width(to).max(dialog::width(&below)) + 4);
    const ARROW: usize = 7;
    if left + ARROW + right > width {
        return Line(vec![head.into(), " ▶ ".into(), Span::new(to, Style::WARN), format!(" {below}").into()]).into();
    }
    let mut canvas = Canvas::new(left + ARROW + right, 4);
    canvas.rect(0, 0, left, 4, Style::DIM);
    canvas.text(2, 1, head, Style::PLAIN);
    canvas.arrow(left + 1, 1, ARROW - 2, Style::DIM);
    canvas.rect(left + ARROW, 0, right, 4, Style::WARN);
    canvas.text(left + ARROW + 2, 1, to, Style::STRONG);
    canvas.text(left + ARROW + 2, 2, &below, Style::DIM);
    canvas.view()
}

struct Create(BTreeSet<String>);

#[derive(Deserialize)]
struct Args {
    repository: String,
    base: String,
    head: String,
    title: String,
    body: String,
    #[serde(default)]
    draft: bool,
}

#[async_trait]
impl Tool for Create {
    fn spec(&self) -> ToolSpec {
        let allowed: Vec<&str> = self.0.iter().map(String::as_str).collect();
        let text = |about: &str| json!({"type": "string", "description": about});
        ToolSpec {
            name: TOOL.into(),
            description: format!(
                "Open a pull request on GitHub and return its address. This is the only way: commands that do it are \
                 refused, as are new repositories and forks. The user allows these repositories, and is asked about any \
                 other: {}",
                if allowed.is_empty() { "none".into() } else { allowed.join(", ") }
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "repository": text("The one to open it in, as owner/name"),
                    "base": text("The branch to merge into"),
                    "head": text("The branch with the changes, which has to be pushed already"),
                    "title": text(""),
                    "body": text("In Markdown"),
                    "draft": {"type": "boolean"}
                },
                "required": ["repository", "base", "head", "title", "body"]
            }),
        }
    }

    fn show(&self, arguments: &Map<String, Value>) -> View {
        let text = |key| argument(arguments, key);
        View::from(Line(vec![format!("{} ▶ ", text("head")).into(), Span::new(text("repository"), Style::STRONG)])).and(text("title"))
    }

    async fn run(&self, arguments: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: Args = match parse(arguments) {
            Ok(args) => args,
            Err(output) => return output,
        };
        let mut command = Command::new("gh");
        // With `=`, a value that starts with a dash is not an option.
        command.args(["pr", "create"]).args([
            format!("--repo={}", args.repository),
            format!("--base={}", args.base),
            format!("--head={}", args.head),
            format!("--title={}", args.title),
            format!("--body={}", args.body),
        ]);
        if args.draft {
            command.arg("--draft");
        }
        command.current_dir(&ctx.cwd).env("GH_PROMPT_DISABLED", "1").stdin(Stdio::null()).kill_on_drop(true);
        let output = tokio::select! {
            () = ctx.cancel.cancelled() => return ToolOutput::error("[Cancelled. The pull request may be open]"),
            output = command.output() => output,
        };
        match output {
            Ok(output) if output.status.success() => ToolOutput::ok(String::from_utf8_lossy(&output.stdout).trim()),
            Ok(output) => ToolOutput::error(format!("gh pr create failed: {}", String::from_utf8_lossy(&output.stderr).trim())),
            Err(error) => ToolOutput::error(format!("Could not run gh: {error}")),
        }
    }
}
