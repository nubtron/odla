use std::sync::Arc;

use async_trait::async_trait;
use futures::{FutureExt, StreamExt, TryStreamExt, stream};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{Tool, ToolCtx, ToolOutput, ToolSpec, parse, items};
use crate::view::View;
use crate::decision::{DecisionModel, Questions};

pub const NAME: &str = "decide";
/// Requests sent at the same time.
const AT_ONCE: usize = 16;

/// Asks a decision model.
pub struct Decide(pub Arc<DecisionModel>);

#[derive(Deserialize)]
struct Args {
    state: Value,
    questions: Questions,
    #[serde(default)]
    each: bool,
}

#[async_trait]
impl Tool for Decide {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: NAME.into(),
            description: "Ask a small, fast model to judge `state`, and get probabilities. It costs almost nothing, so \
                          use it to sort or filter many things, such as search results, instead of reading them all \
                          yourself. It judges what the state means, not sums, counts, comparisons of numbers or \
                          dates, or exact matches in code. An image may be part of the state: an image part, \
                          {type=\"image_url\", image_url={url=...}}, whose URL is a path to an image file, a data: or \
                          https:// URL, or odla:<name> as read(path).image gives in Lua. Give it only what the \
                          questions need, and ask one thing per question. It is less able than you: check what \
                          matters. The state goes to another company, so leave out keys, passwords and personal data."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "state": {"description": "What to judge: a text, a table with named fields, or a list of parts. An image is an image part in it, or a bare odla:<name> (in Lua, read(path).image for an image)"},
                    "questions": {
                        "type": "object",
                        "description": "By a name of your choice, one of: \"a yes or no question\", answered with the \
                                        probability of yes, from 0 to 1; {ask, yes, no}, the same, saying what each \
                                        answer means; {ask, options: {name: meaning}}, answered with {choice, \
                                        probabilities}, where an option such as `none` helps when nothing may fit; \
                                        {ask, levels: [lowest, ..., highest]}, answered with {score}, where 0 is the \
                                        first level. The result has the answers by the same names"
                    },
                    "each": {
                        "type": "boolean",
                        "description": "If true, `state` is a list, each item is judged by itself, and the result is a \
                                        list of answers in the same order"
                    }
                },
                "required": ["state", "questions"]
            }),
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    fn show(&self, arguments: &Map<String, Value>) -> View {
        // What is asked, and about how many things.
        let asked = arguments.get("questions").and_then(Value::as_object).into_iter().flat_map(|questions| questions.values());
        let asked: Vec<&str> = asked.filter_map(|question| question.as_str().or(question["ask"].as_str())).collect();
        (items(arguments, "state") + &asked.join(" ")).into()
    }

    async fn run(&self, arguments: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: Args = match parse(arguments) {
            Ok(args) => args,
            Err(output) => return output,
        };
        tokio::select! {
            () = ctx.cancel.cancelled() => ToolOutput::error("[Cancelled]"),
            answers = self.ask(&args, ctx.whole) => match answers {
                Ok(output) => output,
                Err(error) => ToolOutput::error(format!("{error:#}")),
            }
        }
    }
}

impl Decide {
    async fn ask(&self, args: &Args, whole: bool) -> anyhow::Result<ToolOutput> {
        if !args.each {
            return ToolOutput::json(&self.0.ask(&args.state, &args.questions).await?, whole);
        }
        let Value::Array(items) = &args.state else { anyhow::bail!("with `each`, `state` has to be a list") };
        let asked: Vec<_> = items.iter().map(|item| self.0.ask(item, &args.questions).boxed()).collect();
        let answers: Vec<_> = stream::iter(asked).buffered(AT_ONCE).try_collect().await?;
        ToolOutput::json(&answers, whole)
    }
}
