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
use crate::images;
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
/// found; with neither, the answer is yes or no. `ask`, `yes`, `no`, an
/// option's meaning and a level may each be text or a table with named parts
/// (such as `{question, focus, inspect}` or `{what, not_for, examples}`):
/// the System One format sends a table as it is, and the OpenAI format reads
/// it as text.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Full {
    pub ask: Value,
    /// What the answer means. Both or none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub yes: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Options>,
    /// Lowest first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub levels: Option<Vec<Value>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Options {
    Names(Vec<String>),
    /// What each one means: text, or a table such as `{what, not_for, examples}`.
    Described(BTreeMap<String, Value>),
}

impl Options {
    fn described(&self) -> BTreeMap<String, Value> {
        match self {
            Self::Names(names) => names.iter().map(|name| (name.clone(), name.clone().into())).collect(),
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
    Choice {
        choice: String,
        probabilities: BTreeMap<String, f64>,
        /// How concentrated the probabilities are, where the provider gives one.
        #[serde(skip_serializing_if = "Option::is_none")]
        confidence: Option<f64>,
    },
    /// From 0, the first level, to the last one; between two when unsure. Where
    /// the provider gives them, `probabilities` has one per level, in order,
    /// and `confidence` says how spread they are: a low one is a split answer,
    /// not a place between levels to act on as if it were settled.
    Score {
        score: f64,
        #[serde(skip_serializing_if = "Option::is_none")]
        probabilities: Option<Vec<f64>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        confidence: Option<f64>,
    },
}

pub type Answers = BTreeMap<String, Answer>;

/// What a decision model answered, and the build it said it was: thresholds
/// are probed per build, so a caller that logs judgments logs both.
#[derive(Clone, Debug, PartialEq)]
pub struct Reply {
    pub answers: Answers,
    /// The `model` of the provider's reply, when it names one.
    pub model: Option<String>,
}

/// The kinds a [`Question`] comes down to.
enum Kind {
    YesNo(Option<(Value, Value)>),
    Choice(BTreeMap<String, Value>),
    Score(Vec<Value>),
}

impl Question {
    pub(crate) fn check_yes_no(&self) -> anyhow::Result<()> {
        let (_, kind) = self.parts()?;
        ensure!(matches!(kind, Kind::YesNo(_)), "ask a yes/no question");
        Ok(())
    }

    fn parts(&self) -> anyhow::Result<(Value, Kind)> {
        let full = match self {
            Self::Plain(ask) => { ensure!(!ask.trim().is_empty(), "the question is empty"); return Ok((ask.clone().into(), Kind::YesNo(None))); }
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
        match &full.ask {
            Value::String(ask) => ensure!(!ask.trim().is_empty(), "the question is empty"),
            Value::Object(parts) => ensure!(!parts.is_empty(), "the question is empty"),
            Value::Array(parts) => ensure!(!parts.is_empty(), "the question is empty"),
            _ => bail!("the question has to be text or a table"),
        }
        match &kind {
            Kind::Choice(options) => ensure!(options.len() > 1, "`options` needs two or more"),
            Kind::Score(levels) => ensure!(levels.len() > 1, "`levels` needs two or more"),
            Kind::YesNo(_) => {}
        }
        Ok((full.ask.clone(), kind))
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
    pub async fn ask(&self, state: &Value, questions: &Questions) -> anyhow::Result<Reply> {
        ensure!(!questions.is_empty(), "there are no questions");
        let state = resolve_images(state, self.config.limits.images != Some(false)).await?;
        let mut body = match self.endpoint.format {
            Format::SystemOne => system_one::request(&state, questions),
            Format::Openai => openai::request(&state, questions),
        }?;
        body.insert("model".into(), self.config.model.clone().into());
        body.extend(self.config.limits.request.clone().unwrap_or_default());
        let reply = self.send(&serde_json::to_vec(&body)?).await.with_context(|| format!("asking {}", self.name()))?;
        self.host.used(CallKind::Decision, self.name(), &usage(&reply["usage"], self.config.limits.price.map(Into::into)));
        let model = reported_model(&reply);
        let answers = match self.endpoint.format {
            Format::SystemOne => system_one::answers(&reply, questions),
            Format::Openai => openai::answers(&reply, questions),
        };
        let answers = answers.with_context(|| format!("in the reply of {}", self.name()))?;
        Ok(Reply { answers, model })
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

/// `state` with its image references replaced by image parts holding a usable
/// URL: a bare kept name (`odla:<name>`), or an `image_url` part (OpenAI's
/// `input_image` part will do too) whose URL is a kept name, a path to an
/// image file, or already a `data:`/`http(s):` URL. A model set with
/// `images = false` is asked nothing it cannot see.
async fn resolve_images(state: &Value, sees: bool) -> anyhow::Result<Value> {
    match state {
        Value::String(text) if images::kept(text) => image(text, sees).await,
        Value::Array(items) => {
            let mut resolved = Vec::with_capacity(items.len());
            for item in items {
                resolved.push(Box::pin(resolve_images(item, sees)).await?);
            }
            Ok(resolved.into())
        }
        Value::Object(map) => match image_url(map) {
            Some(url) => image(url, sees).await,
            None => {
                let mut resolved = Map::with_capacity(map.len());
                for (name, value) in map {
                    resolved.insert(name.clone(), Box::pin(resolve_images(value, sees)).await?);
                }
                Ok(resolved.into())
            }
        },
        other => Ok(other.clone()),
    }
}

async fn image(reference: &str, sees: bool) -> anyhow::Result<Value> {
    ensure!(sees, "this decision model is set not to see images (`images = false`)");
    let url = images::data_url(reference).await.with_context(|| format!("the image {reference}"))?;
    Ok(json!({"type": "image_url", "image_url": {"url": url}}))
}

/// The URL an image part names, in either format's spelling.
fn image_url(map: &Map<String, Value>) -> Option<&str> {
    match map.get("type").and_then(Value::as_str) {
        Some("image_url") => map.get("image_url")?.get("url")?.as_str(),
        Some("input_image") => map.get("image_url")?.as_str(),
        _ => None,
    }
}

/// The URL of an image part as [`resolve_images`] writes it, if `value` is one.
fn part_url(value: &Value) -> Option<&str> {
    let map = value.as_object()?;
    if map.get("type").and_then(Value::as_str) != Some("image_url") {
        return None;
    }
    map.get("image_url")?.get("url")?.as_str()
}

/// The URLs of the image parts in `value`, in the order they come.
fn collect<'a>(value: &'a Value, urls: &mut Vec<&'a str>) {
    if let Some(url) = part_url(value) {
        urls.push(url);
    } else {
        match value {
            Value::Array(items) => items.iter().for_each(|item| collect(item, urls)),
            Value::Object(map) => map.values().for_each(|value| collect(value, urls)),
            _ => {}
        }
    }
}

/// `value` with its image parts replaced by a note: what is left is sent as JSON.
fn without_images(value: &Value) -> Value {
    if part_url(value).is_some() {
        return "[image]".into();
    }
    match value {
        Value::Array(items) => Value::Array(items.iter().map(without_images).collect()),
        Value::Object(map) => Value::Object(map.iter().map(|(name, value)| (name.clone(), without_images(value))).collect()),
        other => other.clone(),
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

/// The build a reply says it came from, when it names one. An alias in the
/// settings can move to a new build under the thresholds probed on the old
/// one, so this is what a log of judgments records beside the configured name.
fn reported_model(reply: &Value) -> Option<String> {
    reply["model"].as_str().filter(|model| !model.is_empty()).map(ToOwned::to_owned)
}

/// The `confidence` of an answer, where the provider gives a usable one.
fn confidence(answer: &Value) -> Option<f64> {
    answer["confidence"].as_f64().filter(|confidence| (0.0..=1.0).contains(confidence))
}

/// The probability of each level of a score, in level order, where the provider
/// gives them: System One keys them by level number, the OpenAI format lists
/// them, each on its own or as `{level, probability}`. Anything else is none
/// of this, rather than an error: the score itself was readable.
fn score_probabilities(answer: &Value) -> Option<Vec<f64>> {
    // The levels in order, if `by_level` numbers 0, 1, 2, ... with no gaps.
    let in_order = |mut by_level: Vec<(usize, f64)>| -> Option<Vec<f64>> {
        by_level.sort_by_key(|(level, _)| *level);
        (by_level.iter().enumerate().all(|(index, (level, _))| *level == index) && !by_level.is_empty())
            .then(|| by_level.into_iter().map(|(_, probability)| probability).collect())
    };
    let usable = |probabilities: &[f64]| probabilities.iter().all(|probability| (0.0..=1.0).contains(probability));
    match &answer["probabilities"] {
        Value::Array(items) if !items.is_empty() => {
            // Numbered entries sort into level order; unnumbered ones are listed in it.
            let numbered: Option<Vec<(usize, f64)>> = items
                .iter()
                .map(|item| Some((item["level"].as_u64()?.try_into().ok()?, item["probability"].as_f64()?)))
                .collect();
            if let Some(probabilities) = numbered.and_then(in_order) {
                return Some(probabilities);
            }
            let probabilities: Option<Vec<f64>> =
                items.iter().map(|item| item.as_f64().or_else(|| item["probability"].as_f64())).collect();
            probabilities.filter(|probabilities| usable(probabilities))
        }
        Value::Object(map) if !map.is_empty() => {
            let by_level: Option<Vec<(usize, f64)>> =
                map.iter().map(|(level, probability)| Some((level.parse().ok()?, probability.as_f64()?))).collect();
            by_level.and_then(in_order).filter(|probabilities| usable(probabilities))
        }
        _ => None,
    }
}

/// A question part as text, for a format with nowhere to put a table: its
/// JSON, so named parts stay readable instead of vanishing.
fn words(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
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
        let (state, assets) = assets(state);
        let mut sent = Map::from_iter([("state".into(), state), ("questions".into(), wire.into())]);
        if !assets.is_empty() {
            sent.insert("assets".into(), assets.into());
        }
        Ok(sent)
    }

    /// `state` with each PNG or JPEG image part replaced by the key of its asset,
    /// and the assets, each sent once: how TypeSafe reads them. Other images
    /// stay as parts, for providers that read those.
    fn assets(state: &Value) -> (Value, Map<String, Value>) {
        let mut sent = Map::new();
        let mut seen: Vec<(&str, String)> = Vec::new();
        (replace(state, &mut sent, &mut seen), sent)
    }

    fn replace<'a>(value: &'a Value, sent: &mut Map<String, Value>, seen: &mut Vec<(&'a str, String)>) -> Value {
        if let Some(url) = part_url(value)
            && let Some(format) = ["png", "jpeg"].into_iter().find(|format| url.starts_with(&format!("data:image/{format};base64,")))
        {
            let key = match seen.iter().find(|(held, _)| *held == url) {
                Some((_, key)) => key.clone(),
                None => {
                    let key = format!("image{}", seen.len() + 1);
                    seen.push((url, key.clone()));
                    let data = url.split_once(',').unwrap().1;
                    sent.insert(key.clone(), json!({"type": "image", "format": format, "data_base64": data}));
                    key
                }
            };
            return key.into();
        }
        match value {
            Value::Array(items) => Value::Array(items.iter().map(|item| replace(item, sent, seen)).collect()),
            Value::Object(map) => Value::Object(map.iter().map(|(name, value)| (name.clone(), replace(value, sent, seen))).collect()),
            other => other.clone(),
        }
    }

    pub fn answers(reply: &Value, questions: &Questions) -> anyhow::Result<Answers> {
        read_all(questions, |name| &reply["answers"][name], |answer, kind| {
            Ok(match kind {
                Kind::YesNo(_) => Answer::YesNo(number(&answer["noul"])?),
                Kind::Score(_) => Answer::Score { score: number(&answer["score"])?, probabilities: score_probabilities(answer), confidence: confidence(answer) },
                Kind::Choice(_) => Answer::Choice {
                    choice: answer["choice"].as_str().context("nothing was chosen")?.into(),
                    probabilities: answer["probabilities"].as_object().into_iter().flatten()
                        .map(|(name, value)| Ok((name.clone(), number(value)?)))
                        .collect::<anyhow::Result<_>>()?,
                    confidence: confidence(answer),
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
                Kind::YesNo(None) => json!({"type": "predicate", "name": name, "instructions": words(&ask)}),
                // There is no field for these.
                Kind::YesNo(Some((yes, no))) => json!({
                    "type": "predicate", "name": name,
                    "instructions": format!("{}\n\nTrue means: {}\nFalse means: {}", words(&ask), words(&yes), words(&no))
                }),
                Kind::Choice(options) => json!({
                    "type": "choice", "name": name, "instructions": words(&ask),
                    "choices": options.iter().map(|(value, about)| json!({"value": value, "description": words(about)})).collect::<Vec<_>>()
                }),
                Kind::Score(levels) => json!({
                    "type": "score", "name": name, "instructions": words(&ask),
                    "levels": levels.iter().map(|label| json!({"label": words(label)})).collect::<Vec<_>>()
                }),
            });
        }
        Ok(Map::from_iter([("input".into(), input(state)), ("questions".into(), wire.into())]))
    }

    /// The input as OpenAI reads it: the state as text, unless it holds image
    /// parts, which only parts can say: the rest as JSON or text, and each
    /// image as its own part, in place or after the JSON that named it.
    fn input(state: &Value) -> Value {
        let mut urls = Vec::new();
        collect(state, &mut urls);
        if urls.is_empty() {
            return match state {
                Value::String(text) => text.clone().into(),
                other => other.to_string().into(),
            };
        }
        Value::Array(parts(state))
    }

    fn parts(state: &Value) -> Vec<Value> {
        match state {
            Value::Array(items) => items.iter().flat_map(parts).collect(),
            Value::Object(_) if part_url(state).is_none() => {
                let mut urls = Vec::new();
                collect(state, &mut urls);
                let mut parts = vec![json!({"type": "input_json", "data": without_images(state)})];
                parts.extend(urls.into_iter().map(|url| json!({"type": "input_image", "image_url": url})));
                parts
            }
            Value::Object(_) => vec![json!({"type": "input_image", "image_url": part_url(state).unwrap()})],
            Value::String(text) => vec![json!({"type": "input_text", "text": text})],
            other => vec![json!({"type": "input_text", "text": other.to_string()})],
        }
    }

    pub fn answers(reply: &Value, questions: &Questions) -> anyhow::Result<Answers> {
        let find = |name: &str| {
            reply["answers"].as_array().into_iter().flatten().find(|answer| answer["name"] == name).unwrap_or(&Value::Null)
        };
        read_all(questions, find, |answer, kind| {
            ensure!(answer["type"] != "refusal", "the model refused");
            Ok(match kind {
                Kind::YesNo(_) => Answer::YesNo(number(&answer["probability"])?),
                Kind::Score(_) => Answer::Score { score: number(&answer["score"])?, probabilities: score_probabilities(answer), confidence: confidence(answer) },
                Kind::Choice(_) => Answer::Choice {
                    choice: answer["choice"].as_str().context("nothing was chosen")?.into(),
                    confidence: confidence(answer),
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
                "team": {"choice": "web", "probabilities": {"web": 0.75, "none": 0.25}, "confidence": 0.5},
                "size": {"choice": "big", "probabilities": {"big": 1, "small": 0}},
                "haste": {"score": 0.5, "confidence": 0.1, "probabilities": {"0": 0.5, "1": 0.5}}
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
                {"name": "haste", "type": "score", "score": 0.5, "confidence": 0.1,
                 "probabilities": [{"level": 0, "probability": 0.5}, {"level": 1, "probability": 0.5}]},
                {"name": "bug", "type": "predicate", "probability": 0.9},
                {"name": "done", "type": "predicate", "probability": 0.0},
                {"name": "team", "type": "choice", "choice": "web", "confidence": 0.5,
                 "probabilities": [{"value": "web", "probability": 0.75}, {"value": "none", "probability": 0.25}]},
                {"name": "size", "type": "choice", "choice": "big",
                 "probabilities": [{"value": "big", "probability": 1}, {"value": "small", "probability": 0}]}
            ]}),
            &questions(),
        )
        .unwrap();
        assert_eq!(one, other);
        assert_eq!(json!(one)["bug"], 0.9);
        assert_eq!(json!(one)["team"]["confidence"], 0.5);
        // A score keeps its spread and confidence, not only its place: a split
        // answer is not a settled one between levels.
        assert_eq!(json!(one)["haste"], json!({"score": 0.5, "probabilities": [0.5, 0.5], "confidence": 0.1}));
        // Unusable or absent confidence and probabilities stay out, not zero.
        assert!(json!(one)["size"].get("confidence").is_none());
    }

    #[test]
    fn a_table_question_is_sent_as_it_is_or_flattened() {
        let questions: Questions = serde_json::from_value(json!({
            "team": {
                "ask": {"question": "Whose is `ticket.owner`?", "focus": "The owner, not the reporter", "examples": ["the billing team"]},
                "options": {
                    "web": {"what": "The site", "not_for": "Apps", "examples": ["the web shop"]},
                    "none": "Nobody's"
                }
            },
            "haste": {"ask": "How urgent?", "levels": [{"what": "can wait", "examples": ["someday"]}, "now"]},
            "done": {"ask": "Is it done?", "yes": {"what": "It works"}, "no": "It fails"}
        }))
        .unwrap();
        let state = json!({"ticket": {"owner": "web"}});
        let sent = system_one::request(&state, &questions).unwrap();
        assert_eq!(sent["questions"]["team"]["instructions"]["question"], "Whose is `ticket.owner`?");
        assert_eq!(sent["questions"]["team"]["criteria"]["web"], json!({"what": "The site", "not_for": "Apps", "examples": ["the web shop"]}));
        assert_eq!(sent["questions"]["haste"]["criteria"][0]["what"], "can wait");
        assert_eq!(sent["questions"]["done"]["criteria"]["true"], json!({"what": "It works"}));
        // The OpenAI format has nowhere to put a table, so it reads its JSON.
        let sent = openai::request(&state, &questions).unwrap();
        // BTreeMap order: done, haste, team; options in map order: none, web.
        let team = &sent["questions"][2];
        let flattened = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        assert!(flattened(&team["instructions"]).contains("\"focus\""), "{team}");
        assert!(flattened(&team["choices"][1]["description"]).contains("\"not_for\""), "{team}");
        assert!(flattened(&sent["questions"][0]["instructions"]).contains("True means: {\"what\""), "{}", sent["questions"][0]);
    }

    #[test]
    fn the_reported_build_is_read_off_the_reply() {
        assert_eq!(reported_model(&json!({"model": "jev-1.16.0"})).as_deref(), Some("jev-1.16.0"));
        assert_eq!(reported_model(&json!({"model": ""})), None);
        assert_eq!(reported_model(&json!({})), None);
    }

    #[test]
    fn images_become_assets_and_input_parts() {
        let url = "data:image/png;base64,iVBORw0KGgo=";
        let state = json!({"note": "a screen", "shot": {"type": "image_url", "image_url": {"url": url}}});
        let sent = system_one::request(&state, &questions()).unwrap();
        assert_eq!(sent["state"], json!({"note": "a screen", "shot": "image1"}));
        assert_eq!(sent["assets"], json!({"image1": {"type": "image", "format": "png", "data_base64": "iVBORw0KGgo="}}));
        // The same image again is the same asset, and no image makes no assets.
        let twice = json!([{"type": "image_url", "image_url": {"url": url}}, {"type": "image_url", "image_url": {"url": url}}]);
        let sent = system_one::request(&twice, &questions()).unwrap();
        assert_eq!(sent["state"], json!(["image1", "image1"]));
        assert_eq!(sent["assets"].as_object().unwrap().len(), 1);
        assert!(!system_one::request(&json!("text"), &questions()).unwrap().contains_key("assets"));

        let sent = openai::request(&state, &questions()).unwrap();
        assert_eq!(sent["input"], json!([
            {"type": "input_json", "data": {"note": "a screen", "shot": "[image]"}},
            {"type": "input_image", "image_url": url}
        ]));
        let listed = json!(["a screen", {"type": "image_url", "image_url": {"url": url}}]);
        let sent = openai::request(&listed, &questions()).unwrap();
        assert_eq!(sent["input"], json!([
            {"type": "input_text", "text": "a screen"},
            {"type": "input_image", "image_url": url}
        ]));
    }

    #[tokio::test]
    async fn image_references_become_parts() {
        let url = "data:image/png;base64,AA==";
        let state = json!({"shot": {"type": "input_image", "image_url": url}});
        let part = json!({"type": "image_url", "image_url": {"url": url}});
        assert_eq!(resolve_images(&state, true).await.unwrap(), json!({"shot": part}));
        assert!(resolve_images(&state, false).await.is_err());
        let error = resolve_images(&json!("odla:gone.png"), true).await.unwrap_err();
        assert!(format!("{error:#}").contains("odla:gone.png"), "{error:#}");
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
