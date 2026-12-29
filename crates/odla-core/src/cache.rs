//! Whether the provider's prompt cache was used: a request starts with all of the
//! one before it, so that part should cost little.

use std::time::Duration;

use uuid::Uuid;

use crate::model::{Pricing, Usage};

/// Smaller misses are not worth a line, as in pi.
const LEAST: u64 = 20_000;

/// Much of a request was in the one before it, but not read from the cache.
#[derive(Clone, Debug, PartialEq)]
pub struct CacheMiss {
    pub tokens: u64,
    /// Extra dollars paid for those tokens over reading them from the cache,
    /// when the price is known.
    pub cost: Option<f64>,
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
    pub fn miss(&self, next: &Self, usage: &Usage, price: Option<Pricing>) -> Option<CacheMiss> {
        let tokens = self.tokens.min(next.tokens).saturating_sub(usage.cached_input_tokens.unwrap_or(0));
        (next.cached && tokens >= LEAST).then(|| CacheMiss {
            tokens,
            cost: extra(tokens, usage, price),
            idle: next.at.saturating_sub(self.at),
            model_changed: self.model != next.model,
        })
    }
}

/// What `tokens` cost extra over a cache hit, as in pi: they were billed at
/// the paid input or cache-write rate instead of the cache-read rate. The
/// rates come from the request's own cost breakdown when it has one, else
/// from `price`. `None` when either rate is not known.
fn extra(tokens: u64, usage: &Usage, price: Option<Pricing>) -> Option<f64> {
    let input = usage.input_tokens?;
    let read = usage.cached_input_tokens.unwrap_or(0);
    let written = usage.cache_creation_input_tokens.unwrap_or(0);
    let uncached = input.saturating_sub(read).saturating_sub(written);
    let paid_tokens = uncached + written;
    if paid_tokens == 0 {
        return None;
    }
    // What `count` tokens were billed, from the breakdown or at the list price.
    let billed = |count: u64, part: Option<f64>, per_million: Option<f64>| -> Option<f64> {
        if count == 0 {
            Some(0.0)
        } else if let Some(part) = part {
            Some(part)
        } else {
            per_million.map(|rate| count as f64 * rate / 1_000_000.0)
        }
    };
    let cost = usage.cost;
    let paid = billed(uncached, cost.and_then(|cost| cost.input), price.map(|price| price.input))?
        + billed(written, cost.and_then(|cost| cost.cache_write), price.and_then(|price| price.cache_write))?;
    let read_rate = if read > 0 && let Some(billed) = cost.and_then(|cost| cost.cache_read) {
        billed / read as f64
    } else {
        price.and_then(|price| price.cache_read)? / 1_000_000.0
    };
    Some(tokens as f64 * (paid / paid_tokens as f64 - read_rate).max(0.0))
}

/// Since 1970.
fn time(id: &Uuid) -> Duration {
    let (seconds, nanos) = id.get_timestamp().map(|time| time.to_unix()).unwrap_or_default();
    Duration::new(seconds, nanos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Cost;

    fn previous(tokens: u64, seconds: u64) -> Previous {
        Previous { tokens, model: Some("a/one".into()), at: Duration::from_secs(seconds), cached: true }
    }

    fn cost_of(usage: &Usage, price: Option<Pricing>) -> Option<f64> {
        previous(80_000, 0).miss(&previous(80_000, 60), usage, price).and_then(|miss| miss.cost)
    }

    #[test]
    fn a_miss_costs_the_extra_over_a_cache_hit() {
        let price = Some(Pricing::new(1.0, 10.0).with_cache_read(0.1).with_cache_write(1.25));
        // Nothing read from the cache: the list price says both rates.
        let usage = Usage::new().input_tokens(80_000).cached_input_tokens(0);
        let cost = cost_of(&usage, price).unwrap();
        assert!((cost - 0.072).abs() < 1e-9, "{cost}");
        // Half read from the cache, with the request's own breakdown.
        let usage = Usage::new()
            .input_tokens(80_000)
            .cached_input_tokens(30_000)
            .cost(Cost::from_parts(0.05, 0.0, 0.003, 0.0));
        let cost = cost_of(&usage, price).unwrap();
        assert!((cost - 0.045).abs() < 1e-9, "{cost}");
        // Rewriting the cache is billed at the cache-write rate.
        let usage = Usage::new()
            .input_tokens(80_000)
            .cached_input_tokens(0)
            .cache_creation_input_tokens(80_000)
            .cost(Cost::from_parts(0.0, 0.0, 0.0, 0.1));
        let cost = cost_of(&usage, price).unwrap();
        assert!((cost - 0.092).abs() < 1e-9, "{cost}");
        // Without a breakdown or a price, the cost is not known.
        let usage = Usage::new().input_tokens(80_000).cached_input_tokens(0);
        assert_eq!(cost_of(&usage, None), None);
        // A cache-read rate that is not listed leaves the extra unknown, even
        // with an input price.
        let unpriced = Some(Pricing::new(1.0, 10.0));
        assert_eq!(cost_of(&usage, unpriced), None);
    }
}
