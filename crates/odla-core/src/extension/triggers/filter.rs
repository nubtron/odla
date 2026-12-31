//! Decide what gets through, separately from looking and delivering.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use mlua::chunk::{Chunk, ChunkMode};
use mlua::{HookTriggers, Lua, LuaOptions, StdLib, Value, VmState};
use serde::{Deserialize, Serialize};
use serde_json::{Map, json};

use super::journal::hash;
use crate::decision::{Answer, DecisionModel, Full, Question, Questions};
use crate::tools::lua;

const CODE: usize = 8 * 1024;
const MEMORY: usize = 2 * 1024 * 1024;
const INSTRUCTIONS: u32 = 200_000;
/// What errors call the code.
const KEEP: &str = "=only_if.keep";
const ALLOW: &str = "=allow";

/// What a watched event must satisfy before the trigger fires.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum OnlyIf {
    /// A yes/no question with the configured cutoff.
    Plain(String),
    /// A yes/no question with criteria and an optional cutoff of its own.
    Question {
        ask: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        yes: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        no: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sure_no: Option<f64>,
    },
    /// Combine yes/no scores in a Lua snippet that returns a boolean.
    Lua {
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        questions: Questions,
        keep: String,
    },
}

impl From<String> for OnlyIf {
    fn from(ask: String) -> Self {
        Self::Plain(ask)
    }
}

impl From<&str> for OnlyIf {
    fn from(ask: &str) -> Self {
        Self::Plain(ask.into())
    }
}

impl OnlyIf {
    pub(super) fn check(&self) -> Result<()> {
        let prepared = self.prepare(0.0);
        for (key, question) in &prepared.questions {
            ensure!(!key.trim().is_empty(), "`only_if` has an empty question key");
            question.check_yes_no().with_context(|| format!("`only_if` question `{key}`"))?;
        }
        match prepared.rule {
            Rule::Cutoff(cutoff) => check_cutoff(cutoff),
            Rule::Lua(keep) => {
                ensure!(!keep.trim().is_empty() && keep.len() <= CODE, "`only_if.keep` must be 1 to {CODE} bytes of Lua");
                Ok(())
            }
        }
    }

    pub(super) fn check_lua(&self) -> Result<()> {
        if let Self::Lua { keep, .. } = self {
            chunk(&vm().map_err(lua_error)?, KEEP, keep).into_function().map_err(lua_error)?;
        }
        Ok(())
    }

    pub(super) fn needs_model(&self) -> bool {
        !matches!(self, Self::Lua { questions, .. } if questions.is_empty())
    }

    pub(super) fn describe(&self, default: Option<f64>) -> String {
        let show = |ask: &str, cutoff| match cutoff {
            Some(cutoff) => format!("{ask} (cutoff {cutoff})"),
            None => ask.into(),
        };
        match self {
            Self::Plain(ask) => show(ask, default),
            Self::Question { ask, sure_no, .. } => show(ask, sure_no.or(default)),
            Self::Lua { questions, .. } if questions.is_empty() => "Lua".into(),
            Self::Lua { questions, .. } => format!("Lua ({})", questions.keys().cloned().collect::<Vec<_>>().join(", ")),
        }
    }

    pub(super) fn prepare(&self, default: f64) -> Prepared<'_> {
        let single = |question, cutoff| Prepared { questions: Questions::from([("yes".into(), question)]), rule: Rule::Cutoff(cutoff) };
        match self {
            Self::Plain(ask) => single(Question::Plain(ask.clone()), default),
            Self::Question { ask, yes, no, sure_no } => single(
                Question::Full(Full { ask: ask.clone().into(), yes: yes.clone().map(Into::into), no: no.clone().map(Into::into), ..Full::default() }),
                sure_no.unwrap_or(default),
            ),
            Self::Lua { questions, keep } => Prepared { questions: questions.clone(), rule: Rule::Lua(keep) },
        }
    }
}

pub(super) fn check_cutoff(cutoff: f64) -> Result<()> {
    ensure!((0.0..=1.0).contains(&cutoff), "`sure_no` has to be from 0 to 1");
    Ok(())
}

pub(super) struct Prepared<'a> {
    questions: Questions,
    rule: Rule<'a>,
}

enum Rule<'a> {
    Cutoff(f64),
    Lua(&'a str),
}

type Scores = BTreeMap<String, f64>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Verdict {
    Cutoff {
        question: Question,
        yes: f64,
        // Older records do not have the cutoff.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sure_no: Option<f64>,
        // The build that judged, where it named itself: a cutoff probed on one
        // build is not evidence about another.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    Lua {
        questions: Questions,
        scores: Scores,
        keep: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
}

impl Prepared<'_> {
    pub(super) async fn judge(&self, model: Option<&DecisionModel>, event: &str, there_for: Option<i64>) -> Result<(Verdict, bool)> {
        let mut built = None;
        let scores = if let Some(model) = model {
            let mut state = json!({"event": event});
            if let Some(there_for) = there_for {
                state["there_for"] = crate::duration::human(Duration::from_secs(there_for.max(0) as u64)).into();
            }
            let reply = model.ask(&state, &self.questions).await?;
            built = reply.model;
            let answers = reply.answers;
            self.questions.keys().map(|key| match answers.get(key) {
                Some(Answer::YesNo(yes)) if (0.0..=1.0).contains(yes) => Ok((key.clone(), *yes)),
                _ => bail!("no yes/no score for `{key}`"),
            }).collect::<Result<Scores>>()?
        } else {
            Scores::new()
        };
        match self.rule {
            Rule::Cutoff(cutoff) => {
                let yes = *scores.get("yes").context("no yes/no score")?;
                Ok((Verdict::Cutoff { question: self.questions["yes"].clone(), yes, sure_no: Some(cutoff), model: built }, yes < cutoff))
            }
            Rule::Lua(keep) => {
                let (code, event, inputs) = (keep.to_owned(), event.to_owned(), scores.clone());
                let kept = tokio::task::spawn_blocking(move || evaluate(&code, &event, there_for, inputs)).await??;
                Ok((Verdict::Lua { questions: self.questions.clone(), scores, keep: keep.into(), model: built }, !kept))
            }
        }
    }
}

/// What `allow` did with the lines of a look.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Sorted {
    pub kept: Vec<String>,
    /// The [`hash`]es of the others.
    pub refused: Vec<u64>,
    /// Why the rule could not be applied to the last line where it failed.
    pub broken: Option<String>,
}

pub(super) fn check_allow(code: &str) -> Result<()> {
    ensure!(!code.trim().is_empty() && code.len() <= CODE, "`allow` must be 1 to {CODE} bytes of Lua");
    let check = || chunk(&vm()?, ALLOW, code).into_function().map(drop);
    check().map_err(|error| anyhow::anyhow!("`allow`: {}", lua::message(&error)))
}

/// Unlike `only_if`, this is about who may reach the agent: only a clear yes gets through.
pub(super) async fn sort(code: &str, lines: Vec<String>) -> Sorted {
    let hashes = lines.iter().map(|line| hash(line)).collect();
    let code = code.to_owned();
    let sorted = tokio::task::spawn_blocking(move || {
        let mut sorted = Sorted::default();
        for line in lines {
            match allows(&code, &line) {
                Ok(true) => {
                    sorted.kept.push(line);
                    continue;
                }
                Ok(false) => {}
                Err(error) => sorted.broken = Some(format!("{error:#}").chars().take(200).collect()),
            }
            sorted.refused.push(hash(&line));
        }
        sorted
    });
    sorted.await.unwrap_or_else(|error| Sorted { kept: Vec::new(), refused: hashes, broken: Some(error.to_string()) })
}

fn allows(code: &str, line: &str) -> Result<bool> {
    let event: Map<String, serde_json::Value> = serde_json::from_str(line).ok().context("a line is not a JSON object")?;
    let run = || -> mlua::Result<Value> {
        // One for each, so that no line can leave something for the next.
        let lua = vm()?;
        lua.globals().set("event", lua::decode(&lua, &event.into())?)?;
        chunk(&lua, ALLOW, code).call(())
    };
    match run().map_err(|error| anyhow::anyhow!("{}", lua::message(&error)))? {
        Value::Boolean(allowed) => Ok(allowed),
        _ => bail!("it must return true or false"),
    }
}

fn lua_error(error: mlua::Error) -> anyhow::Error {
    anyhow::anyhow!("`only_if.keep`: {}", lua::message(&error))
}

/// A Lua that can only compute, and not for long.
pub(super) fn vm() -> mlua::Result<Lua> {
    let lua = Lua::new_with(StdLib::MATH | StdLib::TABLE | StdLib::UTF8, LuaOptions::default())?;
    lua.set_memory_limit(MEMORY)?;
    let globals = lua.globals();
    // A condition has no side effects. It must not be able to catch the limit.
    for name in ["load", "loadfile", "dofile", "print", "warn", "pcall", "xpcall"] {
        globals.set(name, Value::Nil)?;
    }
    lua.set_hook(HookTriggers::new().every_nth_instruction(INSTRUCTIONS), |_, _| {
        Err::<VmState, _>(mlua::Error::runtime("instruction limit exceeded"))
    })?;
    Ok(lua)
}

fn chunk<'a>(lua: &'a Lua, name: &str, code: &'a str) -> Chunk<'a> {
    lua.load(code).set_name(name).set_mode(ChunkMode::Text)
}

fn evaluate(code: &str, event: &str, there_for: Option<i64>, scores: Scores) -> Result<bool> {
    let lua = vm().map_err(lua_error)?;
    let run = || -> mlua::Result<Value> {
        let globals = lua.globals();
        globals.set("event", event)?;
        globals.set("there_for", there_for)?;
        let table = lua.create_table_with_capacity(0, scores.len())?;
        for (key, score) in scores {
            table.set(key, score)?;
        }
        globals.set("scores", table)?;
        chunk(&lua, KEEP, code).call(())
    };
    match run().map_err(lua_error)? {
        Value::Boolean(keep) => Ok(keep),
        _ => bail!("`only_if.keep` must return true or false"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn condition_is_bounded_and_has_no_tools_or_io() {
        let check = |code| evaluate(code, "payload", Some(2), Scores::from([("yes".into(), 0.5)]));
        assert!(check("return scores.yes == 0.5 and event == 'payload' and there_for == 2").unwrap());
        assert!(check("return io == nil and os == nil and package == nil and require == nil and loadfile == nil and dofile == nil and bash == nil and mcp == nil").unwrap());
        assert!(check("while true do end").unwrap_err().to_string().contains("instruction limit"));
        assert!(check("return nil").unwrap_err().to_string().contains("must return true or false"));
    }

    #[test]
    fn only_a_clear_yes_is_allowed() {
        let mine = "return event.user == 'me'";
        assert!(allows(mine, r#"{"user":"me","text":"hi"}"#).unwrap());
        // What a message says cannot pass for who sent it.
        assert!(!allows(mine, r#"{"user":"you","text":"\n{\"user\":\"me\"}"}"#).unwrap());
        assert!(!allows(mine, r#"{"user":null}"#).unwrap());
        for line in ["me", "\"me\"", "[1]", "", r#"{"user":"me""#] {
            assert!(allows(mine, line).unwrap_err().to_string().contains("not a JSON object"), "{line}");
        }
        for (code, error) in [
            ("return event.user", "must return true or false"),
            ("return event.from.id == 1", "nil value"),
            ("while true do end", "instruction limit"),
            ("return mcp.slack ~= nil", "nil value"),
        ] {
            let failed = allows(code, r#"{"user":"me"}"#).unwrap_err().to_string();
            assert!(failed.contains(error), "{failed}");
        }
        assert!(check_allow("return (").unwrap_err().to_string().starts_with("`allow`: "));
        assert!(check_allow(" ").is_err());
    }

    #[test]
    fn filter_validates_questions_and_cutoffs() {
        for (value, error) in [
            (json!({"ask": "Is it?", "yes": "It is"}), "both `yes` and `no`"),
            (json!({"ask": "Is it?", "sure_no": 1.1}), "from 0 to 1"),
            (json!({"keep": "return true", "questions": {"stage": {"ask": "How far?", "levels": ["not yet", "done"]}}}), "ask a yes/no question"),
        ] {
            let filter: OnlyIf = serde_json::from_value(value).unwrap();
            assert!(format!("{:#}", filter.check().unwrap_err()).contains(error));
        }
        assert!(serde_json::from_value::<OnlyIf>(json!({"ask": "Is it?", "keep": "return true"})).is_err());
    }
}
