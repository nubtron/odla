use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{Tool, ToolCtx, ToolOutput, ToolSpec, argument, parse};
use crate::dialog::{Input, Key, Press, TextField, WaitReason};
use crate::extension::Host;
use crate::view::{Line, Style, View};

pub struct AskUser(pub Host);

#[derive(Deserialize)]
struct Args {
    question: String,
}

#[async_trait]
impl Tool for AskUser {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ask_user".into(),
            description: "Ask the human a question and wait for a typed answer. Use this when you cannot proceed \
                          without the answer, not for optional follow-up offers. The user can dismiss it.".into(),
            parameters: json!({"type": "object", "properties": {"question": {"type": "string"}}, "required": ["question"]}),
        }
    }

    fn show(&self, arguments: &Map<String, Value>) -> View {
        argument(arguments, "question").into()
    }

    async fn run(&self, arguments: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: Args = match parse(arguments) {
            Ok(args) => args,
            Err(output) => return output,
        };
        let question = args.question.trim();
        if question.is_empty() {
            return ToolOutput::error("Give a question to ask the user.");
        }
        tokio::select! {
            () = ctx.cancel.cancelled() => ToolOutput::error("The question was cancelled."),
            answer = ask(&self.0, question) => match answer {
                Ok(answer) => ToolOutput::ok(answer),
                Err(why) => ToolOutput::error(why),
            },
        }
    }
}

/// The answer, or why there is none, in words for the model: a user who
/// dismissed or closed the question is not one who is not there to ask.
async fn ask(host: &Host, question: &str) -> Result<String, &'static str> {
    let Some(mut dialog) = host.dialog_for(WaitReason::Question).await else {
        return Err("There was no answer, as there is nobody to ask here.");
    };
    let mut field = TextField::default();
    loop {
        dialog.show(View::from(question).and("").and(field.view("Answer: "))
            .and(Line::styled("Enter sends · Esc dismisses", Style::DIM)));
        match dialog.next().await {
            Input::Key(Press { key: Key::Enter, ctrl: false, alt: false, .. }) => {
                let answer = field.text();
                if !answer.trim().is_empty() {
                    return Ok(answer);
                }
            }
            Input::Key(Press { key: Key::Esc, .. }) => return Err("The user dismissed the question without answering."),
            Input::Cancelled => return Err("The user closed the question with Ctrl+C without answering."),
            Input::Closed => return Err("There was no answer, as there is nobody to ask here."),
            Input::Key(press) => { field.key(press); }
            Input::Paste(text) => field.paste(&text),
            Input::Resize(_) | Input::Mouse { .. } | Input::Shown(_) | Input::Picture(_) => {}
        }
    }
}
