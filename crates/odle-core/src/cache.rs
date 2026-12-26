//! Whether the provider's prompt cache was used: a request starts with all of the
//! one before it, so that part should cost little.

use std::time::Duration;

use uuid::Uuid;

use crate::model::Usage;

/// Smaller misses are not worth a line, as in pi.
const LEAST: u64 = 20_000;

/// Much of a request was in the one before it, but not read from the cache.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheMiss {
    pub tokens: u64,
    /// Since the reply before. Providers forget what is not used for a while.
    pub idle: Duration,
    /// Each model has its own cache.
    pub model_changed: bool,
}

/// What is known of the last request of a conversation.
#[derive(Clone, Debug)]
pub(crate) struct Previous {
    tokens: u64,
    model: Option<String>,
    at: Duration,
    /// The cache was used before. Some providers never say so, and then no
    /// tokens from it mean nothing.
    cached: bool,
}

impl Previous {
    /// `id` is that of the reply's entry, which has the time in it.
    pub fn new(before: Option<&Self>, usage: &Usage, model: Option<&str>, id: &Uuid) -> Option<Self> {
        let known = usage.cached_input_tokens.unwrap_or(0) + usage.cache_creation_input_tokens.unwrap_or(0) > 0;
        Some(Self {
            tokens: usage.input_tokens?,
            model: model.map(str::to_owned),
            at: time(id),
            cached: known || before.is_some_and(|before| before.cached),
        })
    }

    /// What `next` should have read from the cache but did not.
    pub fn miss(&self, next: &Self, usage: &Usage) -> Option<CacheMiss> {
        let tokens = self.tokens.min(next.tokens).saturating_sub(usage.cached_input_tokens.unwrap_or(0));
        (next.cached && tokens >= LEAST).then(|| CacheMiss {
            tokens,
            idle: next.at.saturating_sub(self.at),
            model_changed: self.model != next.model,
        })
    }
}

/// Since 1970.
fn time(id: &Uuid) -> Duration {
    let (seconds, nanos) = id.get_timestamp().map(|time| time.to_unix()).unwrap_or_default();
    Duration::new(seconds, nanos)
}
