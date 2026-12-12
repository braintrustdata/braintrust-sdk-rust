//! Provider token usage, normalized to Braintrust's canonical span metrics.
//!
//! Every field of [`UsageMetrics`] corresponds to one canonical Braintrust
//! metric key. A field is `None` when the provider did not report the value
//! and it cannot be computed accurately; absent values are never logged as 0.
mod anthropic;
mod openai;

use serde_json::{Map, Value};
use std::collections::HashMap;

pub use anthropic::extract_anthropic_usage;
pub use openai::extract_openai_usage;
pub(crate) use openai::openai_usage;

/// Token usage for one model call, named after the Braintrust metric keys it
/// is logged as.
///
/// Detail counts are subsets of their totals: cached, cache-creation and audio
/// prompt tokens are included in [`prompt_tokens`](Self::prompt_tokens), and
/// reasoning and audio completion tokens are included in
/// [`completion_tokens`](Self::completion_tokens).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct UsageMetrics {
    prompt_tokens: Option<u32>,
    completion_tokens: Option<u32>,
    tokens: Option<u32>,
    prompt_cached_tokens: Option<u32>,
    prompt_cache_creation_tokens: Option<u32>,
    prompt_cache_creation_5m_tokens: Option<u32>,
    prompt_cache_creation_1h_tokens: Option<u32>,
    prompt_audio_tokens: Option<u32>,
    completion_reasoning_tokens: Option<u32>,
    completion_audio_tokens: Option<u32>,
}

impl UsageMetrics {
    /// Total input tokens, including cache reads, cache writes and audio.
    pub fn prompt_tokens(&self) -> Option<u32> {
        self.prompt_tokens
    }

    /// Total output tokens, including reasoning and audio.
    pub fn completion_tokens(&self) -> Option<u32> {
        self.completion_tokens
    }

    /// Total tokens for the call: the provider's reported total, or the sum of
    /// prompt and completion tokens when both are known.
    pub fn tokens(&self) -> Option<u32> {
        self.tokens
    }

    /// Prompt tokens read from the provider's cache.
    pub fn prompt_cached_tokens(&self) -> Option<u32> {
        self.prompt_cached_tokens
    }

    /// Aggregate prompt tokens written to the provider's cache. `None` when the
    /// provider reported a per-TTL split instead; see
    /// [`prompt_cache_creation_5m_tokens`](Self::prompt_cache_creation_5m_tokens).
    pub fn prompt_cache_creation_tokens(&self) -> Option<u32> {
        self.prompt_cache_creation_tokens
    }

    /// Cache-write tokens for 5-minute TTL entries.
    pub fn prompt_cache_creation_5m_tokens(&self) -> Option<u32> {
        self.prompt_cache_creation_5m_tokens
    }

    /// Cache-write tokens for 1-hour TTL entries.
    pub fn prompt_cache_creation_1h_tokens(&self) -> Option<u32> {
        self.prompt_cache_creation_1h_tokens
    }

    /// Input audio tokens.
    pub fn prompt_audio_tokens(&self) -> Option<u32> {
        self.prompt_audio_tokens
    }

    /// Output tokens used for model reasoning.
    pub fn completion_reasoning_tokens(&self) -> Option<u32> {
        self.completion_reasoning_tokens
    }

    /// Output audio tokens.
    pub fn completion_audio_tokens(&self) -> Option<u32> {
        self.completion_audio_tokens
    }

    /// The reported metrics keyed by their Braintrust metric names.
    pub(crate) fn to_metrics(&self) -> HashMap<String, f64> {
        [
            ("prompt_tokens", self.prompt_tokens),
            ("completion_tokens", self.completion_tokens),
            ("tokens", self.tokens),
            ("prompt_cached_tokens", self.prompt_cached_tokens),
            (
                "prompt_cache_creation_tokens",
                self.prompt_cache_creation_tokens,
            ),
            (
                "prompt_cache_creation_5m_tokens",
                self.prompt_cache_creation_5m_tokens,
            ),
            (
                "prompt_cache_creation_1h_tokens",
                self.prompt_cache_creation_1h_tokens,
            ),
            ("prompt_audio_tokens", self.prompt_audio_tokens),
            (
                "completion_reasoning_tokens",
                self.completion_reasoning_tokens,
            ),
            ("completion_audio_tokens", self.completion_audio_tokens),
        ]
        .into_iter()
        .filter_map(|(key, value)| Some((key.to_string(), f64::from(value?))))
        .collect()
    }
}

/// A reported token count. Missing, non-integer and out-of-range values are
/// treated as unreported rather than coerced.
fn count(object: &Map<String, Value>, key: &str) -> Option<u32> {
    object
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
}

/// The first of `keys` present on `object` as a JSON object.
fn nested<'a>(object: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Map<String, Value>> {
    keys.iter()
        .find_map(|key| object.get(*key))
        .and_then(Value::as_object)
}

/// The `usage` object of a provider response, if present.
fn usage_object(response: &Value) -> Option<&Map<String, Value>> {
    response.get("usage").and_then(Value::as_object)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metric_map_omits_unreported_values() {
        let usage = UsageMetrics {
            prompt_tokens: Some(10),
            completion_reasoning_tokens: Some(0),
            ..UsageMetrics::default()
        };
        assert_eq!(
            usage.to_metrics(),
            HashMap::from([
                ("prompt_tokens".to_string(), 10.0),
                ("completion_reasoning_tokens".to_string(), 0.0),
            ])
        );
        assert!(UsageMetrics::default().to_metrics().is_empty());
    }
}
