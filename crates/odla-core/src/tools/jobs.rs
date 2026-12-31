use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Tool, ToolCtx, ToolOutput, ToolSpec, parse};
use crate::extension::Host;

/// Lists and stops the calls that go on in the background.
pub struct Jobs(pub Host);

#[derive(Deserialize)]
struct Args {
    stop: Option<u32>,
}

#[async_trait]
impl Tool for Jobs {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "jobs".into(),
            description: "List the calls of yours that still run in the background, with the last line each printed, or stop one. \
                          A call that takes very long, that you ask not to wait for, or during which a message comes, \
                          becomes such a background job. You get its result by itself when it ends, so do not call this to wait for one."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {"stop": {"type": "integer", "description": "The number of the background job to stop"}}
            }),
        }
    }

    async fn run(&self, arguments: Value, _: &ToolCtx) -> ToolOutput {
        match parse::<Args>(arguments) {
            Ok(Args { stop: None }) => ToolOutput::ok(self.0.list_jobs()),
            Ok(Args { stop: Some(number) }) if self.0.stop_job(number) => ToolOutput::ok(format!("Stopping background job {number}.")),
            Ok(Args { stop: Some(number) }) => ToolOutput::error(format!("There is no background job {number}. {}", self.0.list_jobs())),
            Err(output) => output,
        }
    }
}
