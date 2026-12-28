//! Decision models, such as Jev: they answer typed questions about some data
//! with probabilities, fast and for very little, and never write text.
//!
//! Questions and answers are the same for every model. A provider differs in
//! its [`Endpoint`], which `models.lua` gives, and in one of two [`Format`]s.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{Context, anyhow, bail, ensure};
use rig_core::catalog::Pricing;
use rig_core::http_client::{self, DynHttpClient, HttpClientExt, Request};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::time::{sleep, timeout};

use crate::agent::CallKind;
use crate::compaction::asked;
use crate::config::ModelConfig;
use crate::extension::Host;
use crate::model::{Cost, Usage};
use crate::provider::{self, Key};

const TIMEOUT: Duration = Duration::from_secs(30);
const TRIES: u32 = 4;
/// The longest wait a 429 may ask for here: a longer one is left to the next ask,
/// which comes for every new line anyway, not waited out inside this one.
const LONG: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    /// TypeSafe's, which OpenRouter uses for the models of all vendors.
    SystemOne,
    /// OpenAI's Decisions API.
    Openai,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Endpoint {
    pub url: String,
    pub format: Format,
}

/// What is asked. Scripts and models write it in the same form.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Question {
    /// A yes or no question, in short.
    Plain(String),
    Full(Full),
}

/// With `options`, one of them is chosen; with `levels`, a place among them is
/// found; with neither, the answer is yes or no.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Full {
    pub ask: String,
    /// What the answer means. Both or none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub yes: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Options>,
    /// Lowest first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub levels: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Options {
    Names(Vec<String>),
    /// What each one means.
    Described(BTreeMap<String, String>),
}

impl Options {
    fn described(&self) -> BTreeMap<String, String> {
        match self {
            Self::Names(names) => names.iter().map(|name| (name.clone(), name.clone())).collect(),
            Self::Described(options) => options.clone(),
        }
    }
}

pub type Questions = BTreeMap<String, Question>;

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Answer {
    /// The probability of yes.
    YesNo(f64),
    Choice { choice: String, probabilities: BTreeMap<String, f64> },
    /// From 0, the first level, to the last one; between two when unsure.
    Score { score: f64 },
}

pub type Answers = BTreeMap<String, Answer>;

/// The kinds a [`Question`] comes down to.
enum Kind {
    YesNo(Option<(String, String)>),
    Choice(BTreeMap<String, String>),
    Score(Vec<String>),
}

impl Question {
    pub(crate) fn check_yes_no(&self) -> anyhow::Result<()> {
        let (ask, kind) = self.parts()?;
        ensure!(!ask.trim().is_empty(), "the question is empty");
        ensure!(matches!(kind, Kind::YesNo(_)), "ask a yes/no question");
        Ok(())
    }

    fn parts(&self) -> anyhow::Result<(&str, Kind)> {
        let full = match self {
            Self::Plain(ask) => return Ok((ask, Kind::YesNo(None))),
            Self::Full(full) => full,
        };
        let kind = match (&full.options, &full.levels, &full.yes, &full.no) {
            (None, None, None, None) => Kind::YesNo(None),
            (None, None, Some(yes), Some(no)) => Kind::YesNo(Some((yes.clone(), no.clone()))),
            (None, None, ..) => bail!("say what both `yes` and `no` mean, or neither"),
            (Some(options), None, None, None) => Kind::Choice(options.described()),
            (None, Some(levels), None, None) => Kind::Score(levels.clone()),
            _ => bail!("give only one of `options`, `levels`, or `yes` and `no`"),
        };
        match &kind {
            Kind::Choice(options) => ensure!(options.len() > 1, "`options` needs two or more"),
            Kind::Score(levels) => ensure!(levels.len() > 1, "`levels` needs two or more"),
            Kind::YesNo(_) => {}
        }
        Ok((&full.ask, kind))
    }
}

pub struct DecisionModel {
    config: ModelConfig,
    endpoint: Endpoint,
    http: DynHttpClient,
    key: Key,
    /// Told what each call took.
    host: Host,
}

impl DecisionModel {
    pub fn new(config: ModelConfig, host: Host) -> anyhow::Result<Self> {
        let endpoint = config.decisions.clone().with_context(|| {
            format!("no `decisions` endpoint is set for the provider {} in init.lua", config.provider)
        })?;
        let http = provider::http(&config)?;
        Ok(Self { key: Key::new(config.clone()), config, endpoint, http, host })
    }

    pub fn name(&self) -> &str {
        &self.config.name
    }

    /// Answer all `questions` about `state`.
    pub async fn ask(&self, state: &Value, questions: &Questions) -> anyhow::Result<Answers> {
        ensure!(!questions.is_empty(), "there are no questions");
        let mut body = match self.endpoint.format {
            Format::SystemOne => system_one::request(state, questions),
            Format::Openai => openai::request(state, questions),
        }?;
        body.insert("model".into(), self.config.model.clone().into());
        body.extend(self.config.limits.request.clone().unwrap_or_default());
        let reply = self.send(&serde_json::to_vec(&body)?).await.with_context(|| format!("asking {}", self.name()))?;
        self.host.used(CallKind::Decision, self.name(), &usage(&reply["usage"], self.config.limits.price.map(Into::into)));
        let answers = match self.endpoint.format {
            Format::SystemOne => system_one::answers(&reply, questions),
            Format::Openai => openai::answers(&reply, questions),
        };
        answers.with_context(|| format!("in the reply of {}", self.name()))
    }

    async fn send(&self, body: &[u8]) -> anyhow::Result<Value> {
        let mut key = self.key.get().await?;
        let mut renewed = false;
        let mut tried = 0;
        loop {
            let request = Request::post(&self.endpoint.url)
                .header("authorization", format!("Bearer {key}"))
                .header("content-type", "application/json")
                .body(body.to_vec().into())?;
            let sent = async { self.http.send(request).await?.into_body().await };
            let (error, pause) = match timeout(TIMEOUT, sent).await {
                Ok(Ok(reply)) => return Ok(serde_json::from_slice(&reply)?),
                Ok(Err(error)) => {
                    if !renewed
                        && error.non_success_status().is_some_and(|status| status.as_u16() == 401)
                        && let Some(new) = self.key.renew(&key).await?
                    {
                        (key, renewed) = (new, true);
                        continue;
                    }
                    (reason(&error), retry_pause(&error, tried + 1))
                }
                Err(_) => (anyhow!("no answer after {} s", TIMEOUT.as_secs()), Some(Duration::from_millis(500 << (tried + 1)))),
            };
            tried += 1;
            let Some(pause) = pause.filter(|_| tried < TRIES) else {
                return Err(error);
            };
            sleep(pause).await;
        }
    }
}

/// Both formats name the counts alike. Only some providers tell the cost; for the
/// others it is by `price`.
fn usage(reported: &Value, price: Option<Pricing>) -> Usage {
    let (input, output) = (reported["input_tokens"].as_u64(), reported["output_tokens"].as_u64());
    let usage = Usage::new()
        .input_tokens(input)
        .output_tokens(output)
        .total_tokens(input.zip(output).map(|(input, output)| input + output));
    let cost = reported["cost"].as_f64().map(Cost::from_total);
    usage.cost(cost.or_else(|| price?.cost(&usage)))
}

/// How long to wait before sending again, if again at all. A 429 is retried only
/// when the provider says how long to wait, and then for that long (a little more,
/// by [`asked`], so sessions told together do not all retry together): asking again
/// sooner, or untold, only brings another 429. Other failures keep the short waits.
fn retry_pause(error: &http_client::Error, attempt: u32) -> Option<Duration> {
    match error.non_success_status() {
        Some(status) if status.as_u16() == 429 => retry_after(error).filter(|wait| *wait <= LONG).map(|wait| asked(wait, attempt)),
        Some(status) => status.is_server_error().then(|| Duration::from_millis(500 << attempt)),
        None => matches!(error, http_client::Error::Transient(_) | http_client::Error::StreamEnded)
            .then(|| Duration::from_millis(500 << attempt)),
    }
}

/// The wait a failed reply asks for, in the seconds form of `Retry-After` (the date
/// form has no seconds to wait by, and guessing is worse than not retrying).
fn retry_after(error: &http_client::Error) -> Option<Duration> {
    let seconds: u64 = error.non_success_headers()?.get("retry-after")?.to_str().ok()?.trim().parse().ok()?;
    Some(Duration::from_secs(seconds))
}

/// The error in the provider's words, if it has any.
fn reason(error: &http_client::Error) -> anyhow::Error {
    if let http_client::Error::InvalidStatusCodeWithDetails { status, body, .. } = error {
        let said = serde_json::from_str::<Value>(body).ok()
            .and_then(|body| Some(body["error"]["message"].as_str().or(body["message"].as_str())?.to_owned()))
            .unwrap_or_else(|| body.chars().take(300).collect());
        return anyhow!("{status}: {said}");
    }
    anyhow!("{error}")
}

fn number(value: &Value) -> anyhow::Result<f64> {
    value.as_f64().with_context(|| format!("expected a number, got {value}"))
}

/// The answer to each question, from what `find` and `read` make of the reply.
fn read_all<'a>(
    questions: &Questions,
    find: impl Fn(&str) -> &'a Value,
    read: impl Fn(&'a Value, Kind) -> anyhow::Result<Answer>,
) -> anyhow::Result<Answers> {
    questions
        .iter()
        .map(|(name, question)| {
            let answer = read(find(name), question.parts()?.1).with_context(|| format!("the answer to `{name}`"))?;
            Ok((name.clone(), answer))
        })
        .collect()
}

mod system_one {
    use super::*;

    pub fn request(state: &Value, questions: &Questions) -> anyhow::Result<Map<String, Value>> {
        let mut wire = Map::new();
        for (name, question) in questions {
            let (ask, kind) = question.parts().with_context(|| format!("the question `{name}`"))?;
            let (kind, criteria) = match kind {
                Kind::YesNo(None) => ("noul", None),
                Kind::YesNo(Some((yes, no))) => ("noul", Some(json!({"true": yes, "false": no}))),
                Kind::Choice(options) => ("choice", Some(json!(options))),
                Kind::Score(levels) => ("score", Some(json!(levels))),
            };
            let mut question = json!({"type": kind, "instructions": ask});
            if let Some(criteria) = criteria {
                question["criteria"] = criteria;
            }
            wire.insert(name.clone(), question);
        }
        Ok(Map::from_iter([("state".into(), state.clone()), ("questions".into(), wire.into())]))
    }

    pub fn answers(reply: &Value, questions: &Questions) -> anyhow::Result<Answers> {
        read_all(questions, |name| &reply["answers"][name], |answer, kind| {
            Ok(match kind {
                Kind::YesNo(_) => Answer::YesNo(number(&answer["noul"])?),
                Kind::Score(_) => Answer::Score { score: number(&answer["score"])? },
                Kind::Choice(_) => Answer::Choice {
                    choice: answer["choice"].as_str().context("nothing was chosen")?.into(),
                    probabilities: answer["probabilities"].as_object().into_iter().flatten()
                        .map(|(name, value)| Ok((name.clone(), number(value)?)))
                        .collect::<anyhow::Result<_>>()?,
                },
            })
        })
    }
}

mod openai {
    use super::*;

    pub fn request(state: &Value, questions: &Questions) -> anyhow::Result<Map<String, Value>> {
        let mut wire = Vec::new();
        for (name, question) in questions {
            let (ask, kind) = question.parts().with_context(|| format!("the question `{name}`"))?;
            wire.push(match kind {
                Kind::YesNo(None) => json!({"type": "predicate", "name": name, "instructions": ask}),
                // There is no field for these.
                Kind::YesNo(Some((yes, no))) => json!({
                    "type": "predicate", "name": name,
                    "instructions": format!("{ask}\n\nTrue means: {yes}\nFalse means: {no}")
                }),
                Kind::Choice(options) => json!({
                    "type": "choice", "name": name, "instructions": ask,
                    "choices": options.iter().map(|(value, about)| json!({"value": value, "description": about})).collect::<Vec<_>>()
                }),
                Kind::Score(levels) => json!({
                    "type": "score", "name": name, "instructions": ask,
                    "levels": levels.iter().map(|label| json!({"label": label})).collect::<Vec<_>>()
                }),
            });
        }
        // It takes text only.
        let input = match state {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        Ok(Map::from_iter([("input".into(), input.into()), ("questions".into(), wire.into())]))
    }

    pub fn answers(reply: &Value, questions: &Questions) -> anyhow::Result<Answers> {
        let find = |name: &str| {
            reply["answers"].as_array().into_iter().flatten().find(|answer| answer["name"] == name).unwrap_or(&Value::Null)
        };
        read_all(questions, find, |answer, kind| {
            ensure!(answer["type"] != "refusal", "the model refused");
            Ok(match kind {
                Kind::YesNo(_) => Answer::YesNo(number(&answer["probability"])?),
                Kind::Score(_) => Answer::Score { score: number(&answer["score"])? },
                Kind::Choice(_) => Answer::Choice {
                    choice: answer["choice"].as_str().context("nothing was chosen")?.into(),
                    probabilities: answer["probabilities"].as_array().into_iter().flatten()
                        .map(|entry| Ok((entry["value"].as_str().context("a choice has no name")?.into(), number(&entry["probability"])?)))
                        .collect::<anyhow::Result<_>>()?,
                },
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn questions() -> Questions {
        serde_json::from_value(json!({
            "bug": "Is it a bug?",
            "done": {"ask": "Is it done?", "yes": "It works", "no": "It fails"},
            "team": {"ask": "Whose is it?", "options": {"web": "The site", "none": "Nobody's"}},
            "size": {"ask": "How big?", "options": ["big", "small"]},
            "haste": {"ask": "How urgent?", "levels": ["can wait", "now"]}
        }))
        .unwrap()
    }

    #[test]
    fn both_formats_give_the_same_answers() {
        let state = json!({"text": "it broke"});
        let sent = system_one::request(&state, &questions()).unwrap();
        assert_eq!(sent["state"], state);
        assert_eq!(sent["questions"]["bug"], json!({"type": "noul", "instructions": "Is it a bug?"}));
        assert_eq!(sent["questions"]["done"]["criteria"], json!({"true": "It works", "false": "It fails"}));
        assert_eq!(sent["questions"]["team"]["criteria"]["web"], "The site");
        assert_eq!(sent["questions"]["size"]["criteria"], json!({"big": "big", "small": "small"}));
        assert_eq!(sent["questions"]["haste"]["criteria"], json!(["can wait", "now"]));
        let one = system_one::answers(
            &json!({"answers": {
                "bug": {"type": "noul", "noul": 0.9}, "done": {"type": "noul", "noul": 0},
                "team": {"choice": "web", "probabilities": {"web": 0.75, "none": 0.25}},
                "size": {"choice": "big", "probabilities": {"big": 1, "small": 0}},
                "haste": {"score": 0.5, "confidence": 0.1}
            }}),
            &questions(),
        )
        .unwrap();

        let sent = openai::request(&state, &questions()).unwrap();
        assert_eq!(sent["input"], r#"{"text":"it broke"}"#);
        assert_eq!(sent["questions"][1]["instructions"], "Is it done?\n\nTrue means: It works\nFalse means: It fails");
        assert_eq!(sent["questions"][4]["choices"][0], json!({"value": "none", "description": "Nobody's"}));
        let other = openai::answers(
            &json!({"answers": [
                {"name": "haste", "type": "score", "score": 0.5}, {"name": "bug", "type": "predicate", "probability": 0.9},
                {"name": "done", "type": "predicate", "probability": 0.0},
                {"name": "team", "type": "choice", "choice": "web",
                 "probabilities": [{"value": "web", "probability": 0.75}, {"value": "none", "probability": 0.25}]},
                {"name": "size", "type": "choice", "choice": "big",
                 "probabilities": [{"value": "big", "probability": 1}, {"value": "small", "probability": 0}]}
            ]}),
            &questions(),
        )
        .unwrap();
        assert_eq!(one, other);
        assert_eq!(json!(one)["bug"], 0.9);
        assert_eq!(json!(one)["haste"], json!({"score": 0.5}));
    }

    #[test]
    fn a_429_is_only_retried_when_the_provider_says_how_long_to_wait() {
        let failed = |status: u16, wait: Option<&'static str>| {
            let mut headers = http_client::HeaderMap::new();
            if let Some(wait) = wait {
                headers.insert("retry-after", http_client::HeaderValue::from_static(wait));
            }
            http_client::Error::non_success_with_details(http_client::StatusCode::from_u16(status).unwrap(), headers, "no".into())
        };
        // Untold, or told to wait longer than LONG: no retry, so no burst of them.
        assert_eq!(retry_pause(&failed(429, None), 1), None);
        assert_eq!(retry_pause(&failed(429, Some("3600")), 1), None);
        // Told: that wait, and never less than it, but up to a fifth more.
        let pause = retry_pause(&failed(429, Some("45")), 1).unwrap();
        assert!((Duration::from_secs(45)..=Duration::from_secs(54)).contains(&pause), "{pause:?}");
        assert_eq!(retry_pause(&failed(503, None), 1), Some(Duration::from_secs(1)));
        assert_eq!(retry_pause(&failed(400, None), 1), None);
    }

    #[test]
    fn a_price_is_for_when_the_provider_tells_no_cost() {
        let price = Some(Pricing::new(2.0, 4.0));
        let mut reported = json!({"input_tokens": 1_000_000, "output_tokens": 500_000});
        let cost = |reported: &Value, price| usage(reported, price).cost.map(|cost| cost.total);
        assert_eq!((cost(&reported, None), cost(&reported, price)), (None, Some(4.0)));
        reported["cost"] = 0.25.into();
        assert_eq!(cost(&reported, price), Some(0.25));
    }

    #[test]
    fn a_wrong_question_or_answer_is_named() {
        for wrong in [
            json!({"ask": "a", "yes": "b"}),
            json!({"ask": "a", "options": ["one"]}),
            json!({"ask": "a", "options": ["b", "c"], "levels": ["d", "e"]}),
        ] {
            let questions = serde_json::from_value(json!({"mine": wrong})).unwrap();
            assert!(format!("{:#}", system_one::request(&Value::Null, &questions).unwrap_err()).contains("`mine`"));
        }
        let questions = serde_json::from_value(json!({"mine": "a"})).unwrap();
        for answers in [system_one::answers, openai::answers] {
            assert!(format!("{:#}", answers(&json!({}), &questions).unwrap_err()).contains("`mine`"));
        }
    }
}
