//! The tools with which the model sets, removes and lists triggers.

use std::sync::Arc;

use anyhow::{bail, ensure};
use async_trait::async_trait;
use jiff::tz::TimeZone;
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::super::{Agents, Claimed, Host};
use crate::tools::{Tool, ToolCtx, ToolOutput, ToolSpec, parse, argument, ui};
use crate::view::View;
use super::filter::OnlyIf;
use super::journal::{LOOK_MAX, Spec, When, YEAR};
use super::when::Schedule;
use super::{Outset, Settings, State, one_word};

/// As `only_if`: tell the agent each time, without a question.
const ALWAYS: &str = "always";

pub struct Create(pub Arc<State>, pub Host);

#[derive(Deserialize)]
pub struct Args {
    name: String,
    at: Option<String>,
    tz: Option<String>,
    wait_for: Option<String>,
    fail_for: Option<String>,
    watch: Option<String>,
    #[serde(default)]
    lua: bool,
    every: Option<u64>,
    within: Option<u64>,
    timeout: Option<u64>,
    again: Option<bool>,
    allow: Option<String>,
    only_if: Option<OnlyIf>,
    judging: Option<u64>,
    judged: Option<usize>,
    prompt: Option<String>,
    run: Option<String>,
    panel: Option<String>,
    #[serde(default)]
    quiet: bool,
    claim: Option<String>,
}

impl Args {
    pub fn spec(&self, settings: &Settings) -> anyhow::Result<Spec> {
        let every = self.every.unwrap_or(settings.every).max(1);
        let when = match (&self.at, &self.wait_for, &self.watch) {
            (Some(at), None, None) => {
                ensure!(self.every.is_none(), "`every` is for scripts; `at` can be cron, such as `*/10 * * * *`");
                When::At(match &self.tz {
                    Some(tz) => Schedule::parse_in(at, Timestamp::now(), tz)?,
                    None => Schedule::parse(at, Timestamp::now(), &TimeZone::system())?,
                })
            }
            (None, Some(script), None) => {
                let (fail_for, cant_fail) = match self.fail_for.as_deref() {
                    Some(text) => match text.strip_prefix("never:") {
                        Some(why) => {
                            ensure!(!why.trim().is_empty(), "`never:` in `fail_for` has to say why it cannot fail");
                            (None, Some(why.trim().to_owned()))
                        }
                        None => (Some(text.to_owned()), None),
                    },
                    None => (None, None),
                };
                When::WaitFor {
                    script: script.clone(),
                    every,
                    within: self.within.map(|within| within.clamp(1, YEAR)),
                    again: self.again.unwrap_or_default(),
                    timeout: self.timeout.map(|timeout| timeout.clamp(1, LOOK_MAX)),
                    fail_for,
                    cant_fail,
                }
            }
            (None, None, Some(script)) => When::Watch {
                script: script.clone(),
                every,
                lua: self.lua,
                timeout: self.timeout.map(|timeout| timeout.clamp(1, LOOK_MAX)),
                within: self.within.map(|within| within.clamp(1, YEAR)),
            },
            _ => bail!("give one of `at`, `wait_for` and `watch`"),
        };
        ensure!(self.again.is_none() || self.wait_for.is_some(), "`again` is for `wait_for`");
        ensure!(self.fail_for.is_none() || self.wait_for.is_some(), "`fail_for` is for `wait_for`");
        ensure!(self.at.is_none() || (self.within.is_none() && self.timeout.is_none()), "`within` and `timeout` are for `wait_for` or `watch`");
        ensure!(self.at.is_some() || self.tz.is_none(), "`tz` is for `at`");
        ensure!(self.watch.is_some() || !self.lua, "`lua` is for `watch`");
        let only_if = self.only_if.clone().filter(|filter| !matches!(filter, OnlyIf::Plain(ask) if ask.trim() == ALWAYS));
        let spec = Spec { when, allow: self.allow.clone(), only_if, judging: self.judging, judged: self.judged, prompt: self.prompt.clone(), run: self.run.clone(), panel: self.panel.clone(), quiet: self.quiet, claim: self.claim.clone() };
        spec.check()?;
        Ok(spec)
    }
}

impl Create {
    async fn create(&self, args: Args, ctx: &ToolCtx) -> anyhow::Result<String> {
        let Self(state, host) = self;
        let name = one_word(&args.name)?;
        let spec = args.spec(&state.settings)?;
        if args.only_if.is_none() && !spec.quiet && !matches!(spec.when, When::At(_)) && state.can_judge(host).await {
            bail!("add `only_if`, a question that tells what is worth a turn from what is not, as a script also fires for \
                   what you did not foresee. Or give `{ALWAYS}`, if each time is worth one whatever it printed");
        }
        if matches!(spec.when, When::WaitFor { fail_for: None, cant_fail: None, .. }) {
            bail!("add `fail_for`, a script that exits with 0 when what is waited for has failed, checked only while \
                   `wait_for` is not there — or `never: <why it cannot fail>` if it cannot fail. Without one a failure \
                   looks exactly like still waiting, until `within` gives up");
        }
        let set = async {
            state.agree(&name, Some(&spec), host).await?;
            let (_asking, note) = match (&spec.claim, host.extension::<Agents>()) {
                (Some(task), Some(agents)) => match agents.claim(host, task).await? {
                    Claimed::Free { asking, note } => (Some(asking), note),
                    Claimed::Taken(by) => bail!(
                        "the trigger was not set, as another session has claimed this:\n{by}\nTell the user who has it. If yours is \
                         about something else after all, or the user wants both, set it without `claim`"
                    ),
                },
                _ => (None, None),
            };
            anyhow::Ok((state.set(&name, &spec, &ctx.cwd, host).await?, note))
        };
        let (Outset { replaced, known, found, next }, note) = tokio::select! {
            set = set => set?,
            () = ctx.cancel.cancelled() => bail!("cancelled"),
        };
        // In the timezone that was asked for, also for a time that comes once.
        let (zone, tz) = match args.tz.as_deref().and_then(|tz| TimeZone::get(tz).ok()) {
            Some(zone) => (zone.clone(), format!(" {}", zone.iana_name().unwrap_or_default())),
            None => (TimeZone::system(), String::new()),
        };
        let next = next.map(|time| format!(" It fires next on {}{tz}.", time.to_zoned_datetime(zone).strftime("%a %-d %b at %H:%M")));
        let known = known.map(|known| format!(" It prints {known} line{} now, which it knows from now on.", if known == 1 { "" } else { "s" }));
        Ok(format!(
            "The trigger `{name}` is {}.{}{}{found} {}; end your turn when there is nothing else to do.{}",
            if replaced { "changed" } else { "set" }, next.unwrap_or_default(), known.unwrap_or_default(),
            match &spec {
                Spec { quiet: true, .. } => "Only the user sees what comes, you are not told",
                Spec { run: Some(_), .. } => "You will be told only if the command fails",
                _ => "You will be told",
            },
            note.map(|note| format!("\n\nAbout its claim: {note}\nIf one is the same, delete this trigger and tell the user who has it.")).unwrap_or_default()
        ))
    }
}

fn filter_schema() -> Value {
    let question = json!({
        "type": "object", "required": ["ask"], "additionalProperties": false,
        "properties": {
            "ask": {"type": "string", "description": "A yes/no question"},
            "yes": {"type": "string", "description": "What counts as yes; give both criteria or neither"},
            "no": {"type": "string", "description": "What counts as no"}
        }
    });
    let mut single = question.clone();
    single["properties"]["sure_no"] = json!({
        "type": "number", "minimum": 0, "maximum": 1,
        "description": "Ignore an event if its probability of yes is below this cutoff. If omitted, use the user's default cutoff."
    });
    json!({
        "description": "With `watch` or `wait_for`, required if a decision model is set. Filters each new line of a `watch`, \
                        or everything `wait_for` printed, with how long it has been there. Give `always` if the script decides, \
                        a yes/no question to drop sure no answers, or a Lua condition to combine scores. Print the evidence \
                        the decision model needs; it does not see the conversation.",
        "anyOf": [
            {"type": "string"},
            single,
            {
                "type": "object", "required": ["keep"], "additionalProperties": false,
                "properties": {
                    "questions": {"type": "object", "additionalProperties": {"anyOf": [{"type": "string"}, question]}},
                    "keep": {
                        "type": "string",
                        "description": "Lua returning true to keep or false to drop. `event` is the text, `there_for` is \
                                        the elapsed seconds or nil, and `scores` maps question names to probabilities of yes. \
                                        For example `return scores.actionable >= 0.4 or scores.failure >= 0.25`. \
                                        No tools or I/O; no decision model is needed if `questions` is omitted."
                    }
                }
            }
        ]
    })
}

#[async_trait]
impl Tool for Create {
    fn spec(&self) -> ToolSpec {
        let mut spec = ToolSpec {
            name: "trigger".into(),
            description: "Tell you something, or run a command, at a time or when something happens outside, such as CI \
                          ending or a new comment. It reaches you during other work, or starts a new turn. Use it rather than wait or look again and again. Give one of \
                          `at`, `wait_for` and `watch`. Returns at once: end your turn when there is nothing else to do. \
                          Triggers stay with the session, also when it is closed and resumed, but fire only while it is \
                          open. The same name again replaces one."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "A word or two"},
                    "at": {
                        "type": "string",
                        "description": "Local time: `+90m`, `09:00`, `2026-12-27 09:00`, or cron for again and again, `0 9 * * 1-5`"
                    },
                    "tz": {"type": "string", "description": "With `at`: the timezone it is in, if not the local one, such as `Europe/Rome`"},
                    "wait_for": {
                        "type": "string",
                        "description": "A bash script that exits with 0 when it is there, 1 to go on waiting, and another \
                                        code when it went wrong. Many commands exit with 1 on errors too, \
                                        so tell these apart. It should only look, not change anything. Print what shows \
                                        how things are, such as the last lines of the log, not only that it happened: \
                                        `only_if` and you go by that. Both scripts get `$ODLA_WAITING`, the seconds waited so far"
                    },
                    "fail_for": {
                        "type": "string",
                        "description": "With `wait_for`, required unless it cannot fail: a bash script looked at only while `wait_for` is not there, \
                                        for all that is a problem, such as the first failed check. \
                                        When it exits with 0 the trigger ends and tells you it failed, with what it printed; 1 means not failed, and another \
                                        code means the check itself is broken. Or give `never: <why it cannot fail>`, which is shown with the trigger. \
                                        It can fail a wait that has gone stale, which checking the thing waited for cannot: \
                                        `test $ODLA_WAITING -gt 1800` exits with 0 once waiting that long is no longer normal"
                    },
                    "watch": {
                        "type": "string",
                        "description": "A bash script that prints a list, one line for each thing, with its id. It fires for \
                                        lines that were not there before, so leave out what always changes, such as ages. Exit 1 is a failed look, \
                                        and it goes on looking; another exit code ends it, with what it printed told once (`os.exit(2)` in Lua)"
                    },
                    "every": {
                        "type": "integer", "minimum": 1,
                        "description": format!("Seconds between two runs of the script (default {})", self.0.settings.every)
                    },
                    "within": {"type": "integer", "minimum": 1, "description": "With `wait_for` or `watch`: give up and tell you after this many seconds without it coming or a new line"},
                    "timeout": {
                        "type": "integer", "minimum": 1, "maximum": LOOK_MAX,
                        "description": format!("With `wait_for` or `watch`: seconds one run of the script may take (default {})", self.0.settings.check_timeout)
                    },
                    "again": {"type": "boolean", "description": "With `wait_for`: go on, and fire each time it is there again"},
                    "allow": {
                        "type": "string",
                        "description": "With `watch`: Lua that returns true for what may reach you or `run`. Always give one if the user \
                                        says whose messages count, or strangers can write what is watched and only some people should be heard. \
                                        The script then prints one JSON object for each line, and `event` is that as a table: \
                                        `return event.user == \"U123\"`. Go by ids that the service sets, not by names or text. Drops what is not \
                                        an object or makes it fail, before `only_if`, which is about what matters. Do not read what it \
                                        refused in another way, such as the whole thread. The user is asked before you change or delete one that has it"
                    },
                    "only_if": filter_schema(),
                    "judging": {
                        "type": "integer", "minimum": 1, "maximum": YEAR,
                        "description": format!("With `only_if`: seconds to filter one look (default {})", self.0.settings.judging)
                    },
                    "judged": {
                        "type": "integer", "minimum": 1,
                        "description": format!("With `only_if`: at most this many events filtered per look (default {})", self.0.settings.judged)
                    },
                    "panel": {
                        "type": "string",
                        "description": format!("Always give one with `wait_for` or `watch`: Lua run after each look, like a `run_parallel` script: \
                                        the same Lua, standard library, tools and permissions, including `dialog` and `panel`. It returns what the user \
                                        sees above the prompt, at most 10 rows, or gives it to `panel(key, view)`. Show how each thing is while \
                                        `phase` is `waiting`, and the outcome big, as it stays until the user goes on: \
                                        `{{banner=\"good\", title=\"CI passed\", text=\"5 checks\"}}` is green with a tick, `bad` is red with an \
                                        exclamation mark, also `warn` and `accent`. Other parts are such as \
                                        `{{line={{{{text=\"● \", style=\"good\"}}, \"lint\"}}}}` and `{{chart=\"spark\", series={{{{\"ms\", state.ms}}}}}}`; {} has all, under Views. \
                                        Besides the globals of a script, it has `output` (all that the script printed, so print what it needs), `phase` \
                                        (`waiting`; `there`, of a `watch` once its script ended it; `failed`), `why` it failed or ended, `name`, `now` in \
                                        seconds, and `state`, a table of at most 16 KB kept between looks. It must take any output, also none. \
                                        Tool calls go through the extensions' hooks as a script's do, and are not shown in the conversation", ui::GUIDE_PATH)
                    },
                    "quiet": {"type": "boolean", "description": "With `wait_for` or `watch`: only show the panel, and never tell you, for when the user just wants to see it"},
                    "claim": {
                        "type": "string",
                        "description": "What you look after with this, in a sentence, such as `new comments on PR 42 of owner/repo`, if no other \
                                        open session should do it too. The trigger is not set if one has claimed the same, and the claim ends with it"
                    },
                    "prompt": {"type": "string", "description": "What to tell you to do then"},
                    "run": {
                        "type": "string",
                        "description": "A bash command to run in place of a turn, with what the script printed as its input. \
                                        You are told only if it fails"
                    }
                },
                "required": ["name"]
            }),
        };
        // Of use only for these.
        if self.1.has_mcp() {
            spec.parameters["properties"]["lua"] = json!({
                "type": "boolean",
                "description": "With `watch`: the script is Lua, not bash, to look with an MCP server: `for _, item in \
                                ipairs(mcp.server.tool{key = \"value\"}.data.items) do print(item.id, item.title) end`. It has \
                                `mcp`, `bash` and the standard library, and starts anew each time. Try the calls \
                                yourself first"
            });
        }
        spec
    }

    fn shell_arguments(&self) -> &'static [&'static str] {
        &["run", "wait_for", "watch"]
    }

    fn show(&self, arguments: &Map<String, Value>) -> View {
        let when = ["at", "wait_for", "watch"].map(|key| argument(arguments, key)).concat();
        let tz = argument(arguments, "tz");
        let shown = View::from(format!("{}: {when}{}{tz}", argument(arguments, "name"), if tz.is_empty() { "" } else { " " }));
        let allow = argument(arguments, "allow");
        if allow.is_empty() { shown } else { shown.and(format!("allows only: {allow}")) }
    }

    async fn run(&self, arguments: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: Args = match parse(arguments) {
            Ok(args) => args,
            Err(output) => return output,
        };
        match self.create(args, ctx).await {
            Ok(text) => ToolOutput::ok(text),
            Err(error) => ToolOutput::error(format!("{error:#}")),
        }
    }
}

pub struct Delete(pub Arc<State>, pub Host);

#[async_trait]
impl Tool for Delete {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "trigger_delete".into(),
            description: "Delete a trigger.".into(),
            parameters: json!({"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]}),
        }
    }

    fn show(&self, arguments: &Map<String, Value>) -> View {
        argument(arguments, "name").into()
    }

    async fn run(&self, arguments: Value, ctx: &ToolCtx) -> ToolOutput {
        #[derive(Deserialize)]
        struct Args {
            name: String,
        }
        match parse::<Args>(arguments) {
            Ok(args) => {
                let delete = async {
                    self.0.ensure_opened(&self.1).await?;
                    self.0.agree(&args.name, None, &self.1).await?;
                    self.0.delete(&args.name, &self.1)
                };
                tokio::select! {
                    deleted = delete => match deleted {
                        Ok(()) => ToolOutput::ok("Deleted"),
                        Err(error) => ToolOutput::error(error.to_string()),
                    },
                    () = ctx.cancel.cancelled() => ToolOutput::error("cancelled"),
                }
            }
            Err(output) => output,
        }
    }
}

pub struct List(pub Arc<State>, pub Host);

#[async_trait]
impl Tool for List {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "triggers".into(),
            description: "List the triggers of this session, and where the journal of what happened to them is.".into(),
            parameters: json!({"type": "object", "properties": {}}),
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOutput {
        if let Err(error) = self.0.ensure_opened(&self.1).await {
            return ToolOutput::error(error.to_string());
        }
        let path = self.0.now.lock().unwrap().path.clone();
        let journal = if path.exists() { format!("\nJournal, one JSON object per line: {}", path.display()) } else { String::new() };
        ToolOutput::ok(self.0.list() + &journal)
    }
}
