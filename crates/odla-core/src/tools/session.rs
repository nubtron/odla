//! Tools about the session itself: what was said, how full it is, and making room.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use async_trait::async_trait;
use jiff::{Timestamp, tz::TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::{Tool, ToolCtx, ToolOutput, ToolSpec, fit, lua, parse};
use crate::view::View;
use crate::config::Config;
use crate::extension::{Host, SessionState, woken};
use crate::mcp::Servers;
use crate::paths;
use crate::message::{AssistantContent, Message, UserContent};
use crate::session::{self, is_summary};
use crate::skills;

pub const HISTORY: &str = "history";
pub const STATUS: &str = "status";
pub const COMPACT: &str = "compact";

/// How many entries a search gives unless told otherwise.
const FOUND: usize = 20;
/// How many lines are shown of each, and how much of a line, in bytes.
const SHOWN: usize = 3;
const BEFORE: usize = 60;
const WIDTH: usize = 300;

/// Searches the session's file, which has also what was summed up.
pub struct History(pub Host);
pub struct Status {
    pub host: Host,
    /// The session's MCP servers, whose state `setup` reports. `None` where
    /// there are none to ask.
    pub mcp: Option<Arc<Servers>>,
}
/// Asks the agent to sum up the conversation after the calls of this reply.
pub struct Compact(pub Host);

#[derive(Deserialize)]
struct Args {
    what: Value,
    limit: Option<usize>,
}

#[derive(Debug, PartialEq, Serialize)]
struct Found {
    entry: usize,
    who: &'static str,
    time: String,
    text: String,
}

#[async_trait]
impl Tool for History {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: HISTORY.into(),
            description: "Look up what was said and done earlier in this session, also what a summary replaced. With \
                          words, finds the entries that have all of them, in any case, newest first: a list of {entry, \
                          who, time, text}, where who is user, assistant, tool or extension, and text has the lines \
                          that match. With the number of an entry, gives all of its text, with a line for each \
                          call that a script made."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "what": {"description": "Words, or the number of an entry"},
                    "limit": {"type": "integer", "description": "The most entries to find, 20 if not given"}
                },
                "required": ["what"]
            }),
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    fn show(&self, arguments: &Map<String, Value>) -> View {
        arguments.get("what").map(|what| what.as_str().map_or_else(|| what.to_string(), str::to_owned)).unwrap_or_default().into()
    }

    async fn run(&self, arguments: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: Args = match parse(arguments) {
            Ok(args) => args,
            Err(output) => return output,
        };
        let Some((_, path)) = self.0.session() else { return ToolOutput::error("There is no session") };
        let whole = ctx.whole;
        let work = tokio::task::spawn_blocking(move || look_up(&path, &args, whole));
        match work.await.map_err(anyhow::Error::from).flatten() {
            Ok(output) => output,
            Err(error) => ToolOutput::error(format!("{error:#}")),
        }
    }
}

fn look_up(path: &Path, args: &Args, whole: bool) -> anyhow::Result<ToolOutput> {
    match &args.what {
        Value::Number(entry) => {
            let entry = entry.as_u64().context("the number of an entry is a whole one")? as usize;
            let mut text = None;
            session::conversation(path, |at, _, message, calls| {
                if at == entry {
                    text = Some(self::text(&message, &calls).1);
                }
            })?;
            let text = text.with_context(|| format!("there is no entry {entry} in this conversation"))?;
            Ok(ToolOutput::ok(fit(text, whole)?))
        }
        Value::String(words) => ToolOutput::json(&find(path, words, args.limit.unwrap_or(FOUND))?, whole),
        _ => anyhow::bail!("`what` is a text with words, or the number of an entry"),
    }
}

fn find(path: &Path, words: &str, limit: usize) -> anyhow::Result<Vec<Found>> {
    let words: Vec<String> = words.split_whitespace().map(str::to_ascii_lowercase).collect();
    anyhow::ensure!(!words.is_empty(), "there are no words to search for");
    // The newest are wanted, but the file has the oldest first.
    let mut found = std::collections::VecDeque::new();
    let mut last = 0;
    session::conversation(path, |entry, time, message, made| {
        last = if calls(&message) { entry } else { 0 };
        let (who, text) = text(&message, &made);
        let Some(text) = excerpt(&text, &words) else { return };
        let time = time.and_then(|time| Timestamp::try_from(time).ok())
            .map(|time| TimeZone::system().to_datetime(time).strftime("%Y-%m-%d %H:%M").to_string());
        found.push_back(Found { entry, who, time: time.unwrap_or_default(), text });
        // One more, as the last may be dropped.
        if found.len() > limit.saturating_add(1) {
            found.pop_front();
        }
    })?;
    // The call that searches has the words too.
    found.pop_back_if(|found| found.entry == last);
    Ok(found.into_iter().rev().take(limit).collect())
}

fn calls(message: &Message) -> bool {
    matches!(message, Message::Assistant(reply) if reply.tool_calls().next().is_some())
}

/// The lines of `text` with the most of `words`, if it has all of them.
fn excerpt(text: &str, words: &[String]) -> Option<String> {
    // Only ASCII, so that places in it are those in `text`.
    let lower = text.to_ascii_lowercase();
    if !words.iter().all(|word| lower.contains(word)) {
        return None;
    }
    let mut lines: Vec<(usize, usize, String)> = Vec::new();
    for (at, (line, lower)) in text.lines().zip(lower.lines()).enumerate() {
        let places: Vec<usize> = words.iter().filter_map(|word| lower.find(word)).collect();
        let Some(first) = places.iter().min() else { continue };
        let start = if line.len() <= WIDTH { 0 } else { line.floor_char_boundary(first.saturating_sub(BEFORE)) };
        let end = line.floor_char_boundary(start + WIDTH);
        let (before, after) = (if start > 0 { "…" } else { "" }, if end < line.len() { "…" } else { "" });
        lines.push((places.len(), at, format!("{before}{}{after}", &line[start..end])));
        // Of equally good ones, the first.
        lines.sort_by_key(|(count, at, _)| (std::cmp::Reverse(*count), *at));
        lines.truncate(SHOWN);
    }
    lines.sort_by_key(|(_, at, _)| *at);
    Some(lines.into_iter().map(|(_, _, line)| line).collect::<Vec<_>>().join("\n"))
}

/// Who a message is from, and what it says, with the `calls` of its scripts. Summaries of the conversation are not
/// in the file as messages.
fn text(message: &Message, calls: &[String]) -> (&'static str, String) {
    let mut who = "user";
    let mut parts = Vec::new();
    match message {
        Message::System { content } => return ("system", content.clone()),
        Message::User { content } => {
            for part in content {
                match part {
                    UserContent::Text(text) if is_summary(&text.text) => {
                        who = "assistant";
                        parts.push(text.text.clone());
                    }
                    UserContent::Text(text) => {
                        if woken(&text.text).is_some() {
                            who = "extension";
                        }
                        parts.push(skills::typed(&text.text).to_owned());
                    }
                    UserContent::ToolResult(result) => {
                        who = "tool";
                        parts.extend(result.content.iter().map(|part| part.to_text("[Image]")));
                    }
                    _ => parts.push("[Image]".into()),
                }
            }
        }
        Message::Assistant(message) => {
            who = "assistant";
            for part in &message.content {
                match part {
                    AssistantContent::Text(text) => parts.push(text.text.clone()),
                    AssistantContent::ToolCall(call) => {
                        let name = call.function.name.as_str();
                        // A script is easier to read, and to find, as it is.
                        let about = lua::text(name, &call.function.arguments)
                            .map_or_else(|| call.function.arguments_json().to_string(), |code| format!("\n{code}"));
                        parts.push(format!("[Tool call] {name} {about}"));
                    }
                    _ => {}
                }
            }
        }
    }
    if !calls.is_empty() {
        parts.push(format!("[Calls in scripts]\n{}", calls.join("\n")));
    }
    (who, parts.join("\n"))
}

#[derive(Deserialize)]
struct StatusArgs {
    about: Option<String>,
}

#[async_trait]
impl Tool for Status {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: STATUS.into(),
            description: "The state of this session: {model, effort, trusted, cwd, context, limit, cost, session}. trusted says \
                          whether this project's instructions and skills are used; when it is false they are not, and \
                          `/trust` is the user's to run. context is about how many tokens the conversation has, and \
                          beyond limit older messages are summed up by themselves, so never hurry or stop early because \
                          of it. cost is that of the whole session in dollars, and session is its file. With \
                          {about = \"setup\"} it also reports odla's own setup: config_files (where the settings live and \
                          whether they exist), roles (the provider/model and effort of main, worker, flash and scout, \
                          and of decision and compact when set), mcp (each server's state in this session), and \
                          skill_problems when a skill file cannot be used. For configuring odla itself, follow the \
                          `odla-config` skill. Nothing secret is in it: no keys or header values."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "about": {"type": "string", "enum": ["setup"], "description": "\"setup\" for odla's own setup: config files, roles and MCP servers"}
                }
            }),
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    fn show(&self, _: &Map<String, Value>) -> View {
        View::default()
    }

    async fn run(&self, arguments: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: StatusArgs = match parse(arguments) {
            Ok(args) => args,
            Err(output) => return output,
        };
        let about = args.about.as_deref().unwrap_or_default();
        if !about.is_empty() && about != "setup" {
            return ToolOutput::error(format!("status knows no `{about}`. Use status({{about = \"setup\"}}) for odla's own setup, or status()"));
        }
        let state = self.host.state();
        let cwd = self.host.cwd();
        let mut status = session_status(&state, self.host.session().map(|(_, path)| path), cwd.clone());
        if about == "setup" {
            let trusted = state.trusted;
            let work = tokio::task::spawn_blocking(move || setup_work(cwd, trusted)).await;
            let (roles, problems) = match work {
                Ok(work) => work,
                Err(error) => return ToolOutput::error(error.to_string()),
            };
            status["roles"] = roles;
            status["config_files"] = config_files();
            if !problems.is_empty() {
                status["skill_problems"] = json!(problems);
            }
            if let Some(servers) = &self.mcp {
                status["mcp"] = mcp_servers(servers);
            }
        }
        ToolOutput::json(&status, ctx.whole).unwrap_or_else(|error| ToolOutput::error(error.to_string()))
    }
}

/// The session's own state, without odla's setup.
fn session_status(state: &SessionState, file: Option<PathBuf>, cwd: Option<PathBuf>) -> Value {
    json!({"model": state.model, "effort": state.effort, "trusted": state.trusted, "cwd": cwd,
        "context": state.context, "limit": state.limit, "cost": state.cost, "session": file})
}

/// The roles' models and efforts, as the settings resolve them now, and what is
/// wrong with skill files that cannot be used. Reading the settings runs the
/// user's `init.lua`, so this is done where it cannot block.
fn setup_work(cwd: Option<PathBuf>, trusted: bool) -> (Value, Vec<String>) {
    let problems = cwd.as_deref().map(|cwd| skills::load(cwd, trusted).problems).unwrap_or_default();
    let roles = match Config::load() {
        Err(error) => json!({"error": format!("{error:#}")}),
        Ok(config) => {
            let mut roles = Map::new();
            // Resolving a name constructs no client, so no key is asked for.
            for role in ["main", "worker", "flash", "scout"] {
                let resolved = match config.model(role) {
                    Ok(model) => json!({"model": model.name, "effort": config.default_effort(&model).name()}),
                    Err(error) => json!({"error": format!("{error:#}")}),
                };
                roles.insert(role.into(), resolved);
            }
            match config.decision_model() {
                Ok(Some(model)) => {
                    roles.insert("decision".into(), json!({"model": model.name}));
                }
                Ok(None) => {}
                Err(error) => {
                    roles.insert("decision".into(), json!({"error": format!("{error:#}")}));
                }
            }
            if let Ok(main) = config.model("main") {
                match config.compaction_model(&main) {
                    Ok(Some(model)) => {
                        roles.insert("compact".into(), json!({"model": model.name}));
                    }
                    Ok(None) => {}
                    Err(error) => {
                        roles.insert("compact".into(), json!({"error": format!("{error:#}")}));
                    }
                }
            }
            Value::Object(roles)
        }
    };
    (roles, problems)
}

/// Where odla's settings are, and whether each is there. Their contents are
/// the user's to read, not this tool's to report.
fn config_files() -> Value {
    let home = paths::home();
    let files = [("init.lua", home.join("init.lua")), ("mcp.json", paths::mcp()), ("trust.json", paths::trust()), ("sessions", paths::sessions())];
    let mut out = Map::new();
    for (name, path) in files {
        out.insert(name.into(), json!({"path": path, "exists": path.exists()}));
    }
    Value::Object(out)
}

/// Each MCP server's state in this session. Asking holds no server and starts
/// none: `not_started` is one that has not been used yet.
fn mcp_servers(servers: &Servers) -> Value {
    let list: Vec<Value> = servers.iter().map(|server| {
        let mut out = json!({"name": server.name});
        if let Some(tools) = server.running() {
            out["state"] = json!("running");
            out["tools"] = json!(tools);
        } else if let Some(error) = server.last_error() {
            out["state"] = json!("failed");
            out["error"] = json!(error);
        } else if server.needs_sign_in() {
            out["state"] = json!("needs_sign_in");
        } else {
            out["state"] = json!("not_started");
        }
        out
    }).collect();
    json!({"problems": servers.problems, "servers": list})
}

#[async_trait]
impl Tool for Compact {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: COMPACT.into(),
            description: "Have older messages replaced with a summary once the calls of this reply are done; then you go on. \
                          It happens by itself when the context is full, so use it only when you finished a part of a \
                          long task, much is left to do, and you no longer need the details."
                .into(),
            parameters: json!({"type": "object", "properties": {}}),
        }
    }

    fn show(&self, _: &Map<String, Value>) -> View {
        View::default()
    }

    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOutput {
        let state = self.0.state();
        if state.context < state.worth_it {
            return ToolOutput::error(format!(
                "Not worth it yet: the conversation has about {} tokens, and it takes {}. Go on without.",
                state.context, state.worth_it
            ));
        }
        self.0.ask_to_compact(true);
        ToolOutput::ok("Older messages are summed up after this.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{AssistantMessage, ToolCall, ToolFunction, ToolResultContent};
    use crate::session::Session;

    fn call(code: &str) -> (Message, Message) {
        let call = ToolCall::from_wire("1", ToolFunction::new("lua".try_into().unwrap(), json!({"code": code})));
        let result = call.result(vec![ToolResultContent::text(format!("ran\nERROR in {code}\nend"))]);
        (Message::Assistant(AssistantMessage::new(vec![AssistantContent::ToolCall(call)])), Message::User { content: vec![UserContent::ToolResult(result)] })
    }

    #[cfg(unix)]
    #[test]
    fn finds_what_was_summed_up_but_not_other_branches_or_itself() {
        let root = tempfile::tempdir().unwrap();
        let mut session = Session::create_in(root.path(), Path::new("/p"));
        let path = session.path.clone();
        let (asks, answers) = call("print(1)\nlook('needle')");
        for message in [&Message::user("the first needle"), &asks] {
            session.append(message).unwrap();
        }
        session.append_with(&answers, vec!["read src/hay.rs".into(), "bash make [exit code 2]".into()]).unwrap();
        session.append(&Message::assistant("done")).unwrap();
        session.compact(&session::summary_message("a needle was found"), 4).unwrap();
        session.append(&Message::user("a needle on another branch")).unwrap();
        session.append(&Message::assistant("left")).unwrap();
        // Back to before that prompt.
        let tree = Session::tree(&path).unwrap();
        let node = tree.iter().find(|node| node.label.contains("another branch")).unwrap();
        let (mut session, _) = node.select(&path).unwrap();
        session.append(&Message::user("go on")).unwrap();
        session.append(&call("history('needle')").0).unwrap();

        let found = find(&path, "NEEDLE", 20).unwrap();
        assert_eq!(found.iter().map(|found| (found.entry, found.who)).collect::<Vec<_>>(), [(4, "tool"), (3, "assistant"), (2, "user")]);
        assert_eq!(found[1].text, "look('needle')");
        assert_eq!(found[2].time.len(), "2026-01-01 00:00".len());
        assert_eq!(find(&path, "needle", 1).unwrap(), found[..1]);
        assert_eq!(find(&path, "needle error", 20).unwrap()[0].text, "ERROR in print(1)\nlook('needle')");
        let calls = find(&path, "hay.rs", 20).unwrap();
        assert_eq!((calls.len(), calls[0].entry, calls[0].text.as_str()), (1, 4, "read src/hay.rs"));
        assert!(find(&path, "needle nowhere", 20).unwrap().is_empty());
        assert!(find(&path, " ", 20).is_err());

        let get = |what: Value| look_up(&path, &Args { what, limit: None }, false).map(|output| output.text).map_err(|error| error.to_string());
        assert_eq!(get(json!(2)).unwrap(), "the first needle");
        assert!(get(json!(4)).unwrap().ends_with("end\n[Calls in scripts]\nread src/hay.rs\nbash make [exit code 2]"));
        assert_eq!(get(json!(7)).unwrap_err(), "there is no entry 7 in this conversation");
        assert!(get(json!(true)).is_err());
    }

    #[test]
    fn the_session_status_says_whether_the_project_is_trusted() {
        let state = SessionState { model: "a/b".into(), trusted: true, ..Default::default() };
        let status = session_status(&state, Some(PathBuf::from("/s")), Some(PathBuf::from("/p")));
        assert_eq!(status["model"], json!("a/b"));
        assert_eq!(status["trusted"], json!(true));
        assert_eq!(status["cwd"], json!("/p"));
        assert_eq!(status["session"], json!("/s"));
        let files = config_files();
        for name in ["init.lua", "mcp.json", "trust.json", "sessions"] {
            assert!(files[name]["path"].as_str().is_some_and(|path| path.ends_with(name)), "{files}");
            assert!(files[name]["exists"].is_boolean());
        }
        assert_eq!(mcp_servers(&Servers::default()), json!({"problems": [], "servers": []}));
    }

    #[test]
    fn long_lines_are_shown_around_the_words() {
        let words = ["needle".to_owned()];
        let text = excerpt(&format!("{}É needle{}", "é".repeat(500), "ü".repeat(500)), &words).unwrap();
        assert!(text.starts_with('…') && text.contains("É needle") && text.ends_with('…'), "{text}");
        assert!(text.len() <= WIDTH + 6);
        assert_eq!(excerpt("needle 1\nneedle 2\nx\nneedle 3\nneedle 4", &words).unwrap(), "needle 1\nneedle 2\nneedle 3");
    }
}
