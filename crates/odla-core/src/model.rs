//! What the agent needs from a model, whoever serves it.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::message::Message;
use crate::tools::ToolSpec;

pub use rig_core::catalog::Pricing;
pub use rig_core::completion::{Cost, Usage};

/// How much a model writes, apart from what it thinks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verbosity {
    Low,
    Medium,
    High,
}

/// How fast, and at what price, a provider serves a request: cheaper and slower, or
/// dearer and sooner. Which of these a provider takes, and how it spells them, is
/// the provider's (rig's translation where it has one); a provider that takes none
/// of them refuses the request instead of ignoring the setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceTier {
    /// The provider chooses.
    Auto,
    /// The standard tier.
    Default,
    /// Cheaper, slower processing.
    Flex,
    /// Faster, dearer processing.
    Priority,
}

/// How much a model thinks, least first. Which of these a model takes is in
/// [`crate::provider::efforts`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Off,
    Minimal,
    Low,
    #[default]
    Medium,
    High,
    XHigh,
    Max,
}

impl Effort {
    pub const ALL: [Self; 7] = [Self::Off, Self::Minimal, Self::Low, Self::Medium, Self::High, Self::XHigh, Self::Max];

    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// This one if it is in `levels`, which has the least first; else the next
    /// one up, else the highest. `None` when there are no levels.
    pub fn within(self, levels: &[Self]) -> Option<Self> {
        levels.iter().find(|level| **level >= self).or(levels.last()).copied()
    }

    /// `low, medium or high`, for messages.
    pub fn list(levels: &[Self]) -> String {
        let names: Vec<&str> = levels.iter().map(|level| level.name()).collect();
        match names.split_last() {
            Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
            _ => names.concat(),
        }
    }
}

impl std::str::FromStr for Effort {
    type Err = anyhow::Error;

    fn from_str(name: &str) -> anyhow::Result<Self> {
        let found = Self::ALL.into_iter().find(|effort| effort.name() == name);
        found.ok_or_else(|| anyhow::anyhow!("it has to be {}", Self::list(&Self::ALL)))
    }
}

/// One model call. Messages are shared, so cloning a request is cheap.
#[derive(Clone, Debug)]
pub struct Request {
    pub system: String,
    pub messages: Vec<Arc<Message>>,
    pub tools: Vec<ToolSpec>,
    pub effort: Effort,
    /// Stable for a conversation, so the provider can reuse its prompt cache.
    pub session_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Delta {
    Text(String),
    Reasoning(String),
    /// The model started supplying input for the named tool. It is not running yet.
    ToolInput(String),
    /// A piece of a tool call's arguments, in JSON.
    Arguments(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyTime {
    /// From the first to the last piece of output.
    Streamed(Duration),
    /// From request to completion when hidden reasoning or buffering made it
    /// impossible to time generation separately.
    EndToEnd(Duration),
}

impl ReplyTime {
    /// Shorter samples say more about the network than the model.
    pub const MIN_SAMPLE: Duration = Duration::from_millis(100);
}

#[derive(Clone, Debug)]
pub struct Turn {
    pub message: Message,
    pub usage: Usage,
    pub time: ReplyTime,
    /// The reply hit the output limit, so its last part may be cut short.
    pub truncated: bool,
}

/// When the same request may succeed, as codex sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retry {
    Never,
    /// After a longer pause, unless the provider said how long: it has too much to do.
    Busy,
    Soon,
    /// Once there is a connection again.
    Online,
}

#[derive(Clone, Debug, thiserror::Error)]
#[error("{message}")]
pub struct ModelError {
    pub message: String,
    pub retry: Retry,
    /// No reply had begun, so a few quick tries come first.
    pub quick: bool,
    /// The request holds more than the model can read.
    pub overflow: bool,
    /// How long the provider asks to wait before the next request.
    pub wait: Option<Duration>,
    /// What the call took all the same, if the provider said so.
    pub usage: Option<Box<Usage>>,
}

impl ModelError {
    pub fn fatal(message: impl Into<String>) -> Self {
        Self { message: message.into(), retry: Retry::Never, quick: false, overflow: false, wait: None, usage: None }
    }
}

/// Room left in the context for the reply, as in pi.
const RESERVE: u64 = 16_384;

/// How many tokens may be used of `window` before older messages are summed up.
pub fn compaction_limit(window: u64) -> u64 {
    // The reserve would leave nothing of a very small window.
    window.saturating_sub(RESERVE).max(window / 2)
}

/// Drop the returned future to cancel the call.
#[async_trait]
pub trait ModelClient: Send + Sync {
    /// `vendor/model`.
    fn name(&self) -> &str;

    /// The most tokens one request may hold, when known.
    fn context_window(&self) -> Option<u64> {
        None
    }

    /// Sum up older messages when the context is larger than this.
    fn compact_at(&self) -> Option<u64> {
        self.context_window().map(compaction_limit)
    }

    /// What it costs, when known.
    fn price(&self) -> Option<Pricing> {
        None
    }

    /// How long the provider remembers a conversation, to read it for less.
    fn cache_lifetime(&self) -> Option<Duration> {
        None
    }

    async fn stream(
        &self,
        request: Request,
        on_delta: &mut (dyn FnMut(Delta) + Send),
    ) -> Result<Turn, ModelError>;
}
