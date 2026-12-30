//! Let the model close this session when it is done, as `/quit` does for the user.
//!
//! The tool only asks: the agent ends the turn once the calls of that reply
//! have their results, and tells the front end with [`Event::Exit`]. Only the
//! terminal interface has somewhere to exit to, so there is no tool in
//! `odla "..."` or over ACP, where closing down is the client's to ask for.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{Extension, Host, Loader};
use crate::tools::{Tool, ToolCtx, ToolOutput, ToolSpec};
use crate::view::View;

pub(super) const NAME: &str = "exit";

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {}

pub(super) fn load(loader: &Loader) -> anyhow::Result<Option<Arc<dyn Extension>>> {
    let _: Settings = loader.settings()?;
    Ok(loader.interactive.then(|| Arc::new(Exit) as _))
}

struct Exit;

#[async_trait]
impl Extension for Exit {
    fn name(&self) -> &'static str {
        NAME
    }

    fn tools(&self, host: &Host) -> Vec<Arc<dyn Tool>> {
        vec![Arc::new(ExitTool(host.clone()))]
    }
}

/// Asks for this odla to exit after the calls of this reply.
struct ExitTool(Host);

#[async_trait]
impl Tool for ExitTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: NAME.into(),
            description: "Exit this session: once the calls of this reply have their results, odla closes in the terminal \
                          (printing how to resume it) and no further reply is made. Use it only when the work is done and \
                          you were asked to exit when done, or to quit this session. Put your final answer in this same \
                          reply, and make this the last call: nothing is said afterwards, prompts queued meanwhile are \
                          lost, and background jobs end with odla."
                .into(),
            parameters: json!({"type": "object", "properties": {}}),
        }
    }

    fn show(&self, _: &Map<String, Value>) -> View {
        View::default()
    }

    async fn run(&self, _: Value, _: &ToolCtx) -> ToolOutput {
        self.0.exit();
        ToolOutput::ok("Odla exits after the calls of this reply.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolCtx;
    use tokio_util::sync::CancellationToken;

    // The tool takes no arguments; what it must do is leave the asking on the host.
    #[tokio::test]
    async fn calling_exit_asks_the_host_to_exit() {
        let host = Host::new(|_| None);
        assert!(!host.take_exit());
        let ctx = ToolCtx { cwd: std::env::current_dir().unwrap(), env: Default::default(), cancel: CancellationToken::new(), whole: false, printed: Default::default() };
        let output = ExitTool(host.clone()).run(json!({}), &ctx).await;
        assert!(!output.is_error && output.text.contains("exits"), "{output:?}");
        assert!(host.take_exit());
        assert!(!host.take_exit());
    }
}
