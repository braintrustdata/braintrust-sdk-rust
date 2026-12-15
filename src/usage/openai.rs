//! OpenAI Chat Completions and Responses usage.
use super::{count, nested, usage_object, UsageMetrics};
use serde_json::{Map, Value};

/// Extract usage from an OpenAI Chat Completions or Responses API response.
///
/// Reads `prompt_tokens`/`input_tokens`, `completion_tokens`/`output_tokens`,
/// `total_tokens`, and the cached, audio and reasoning counts in the
/// `*_tokens_details` objects. Returns empty metrics when the response has no
/// `usage` object.
pub fn extract_openai_usage(response: &Value) -> UsageMetrics {
    usage_object(response).map(openai_usage).unwrap_or_default()
}

/// Normalize an OpenAI `usage` object.
pub(crate) fn openai_usage(usage: &Map<String, Value>) -> UsageMetrics {
    let prompt_tokens = count(usage, "prompt_tokens").or_else(|| count(usage, "input_tokens"));
    let completion_tokens =
        count(usage, "completion_tokens").or_else(|| count(usage, "output_tokens"));
    let tokens = count(usage, "total_tokens").or_else(|| {
        prompt_tokens.and_then(|prompt| completion_tokens.and_then(|c| prompt.checked_add(c)))
    });
    let prompt_details = nested(usage, &["prompt_tokens_details", "input_tokens_details"]);
    let completion_details = nested(
        usage,
        &["completion_tokens_details", "output_tokens_details"],
    );
    let prompt_detail = |key| prompt_details.and_then(|details| count(details, key));
    let completion_detail = |key| completion_details.and_then(|details| count(details, key));

    UsageMetrics {
        prompt_tokens,
        completion_tokens,
        tokens,
        prompt_cached_tokens: prompt_detail("cached_tokens"),
        prompt_cache_creation_tokens: prompt_detail("cache_creation_tokens"),
        prompt_audio_tokens: prompt_detail("audio_tokens"),
        completion_reasoning_tokens: completion_detail("reasoning_tokens"),
        completion_audio_tokens: completion_detail("audio_tokens"),
        ..UsageMetrics::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;

    fn metrics(response: Value) -> HashMap<String, f64> {
        extract_openai_usage(&response).to_metrics()
    }

    fn expected<const N: usize>(entries: [(&str, f64); N]) -> HashMap<String, f64> {
        entries
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect()
    }

    // Shape of `test/llm_span/openai/reasoning_completions.yaml`.
    #[test]
    fn chat_completion_usage_maps_to_canonical_metrics() {
        let response = json!({
            "usage": {
                "prompt_tokens": 1200,
                "completion_tokens": 300,
                "total_tokens": 1500,
                "prompt_tokens_details": {"cached_tokens": 1024, "audio_tokens": 0},
                "completion_tokens_details": {
                    "reasoning_tokens": 192,
                    "audio_tokens": 0,
                    "accepted_prediction_tokens": 7,
                    "rejected_prediction_tokens": 3
                }
            }
        });

        assert_eq!(
            metrics(response),
            expected([
                ("prompt_tokens", 1200.0),
                ("completion_tokens", 300.0),
                ("tokens", 1500.0),
                ("prompt_cached_tokens", 1024.0),
                ("prompt_audio_tokens", 0.0),
                ("completion_reasoning_tokens", 192.0),
                ("completion_audio_tokens", 0.0),
            ])
        );
    }

    // Shape of `test/llm_span/openai/reasoning.yaml` (Responses API).
    #[test]
    fn responses_usage_maps_to_canonical_metrics() {
        let response = json!({
            "usage": {
                "input_tokens": 80,
                "output_tokens": 420,
                "total_tokens": 500,
                "input_tokens_details": {"cached_tokens": 0},
                "output_tokens_details": {"reasoning_tokens": 384}
            }
        });

        assert_eq!(
            metrics(response),
            expected([
                ("prompt_tokens", 80.0),
                ("completion_tokens", 420.0),
                ("tokens", 500.0),
                ("prompt_cached_tokens", 0.0),
                ("completion_reasoning_tokens", 384.0),
            ])
        );
    }

    #[test]
    fn total_is_computed_only_when_both_sides_are_reported() {
        assert_eq!(
            metrics(json!({"usage": {"prompt_tokens": 3, "completion_tokens": 4}})),
            expected([
                ("prompt_tokens", 3.0),
                ("completion_tokens", 4.0),
                ("tokens", 7.0),
            ])
        );
        assert_eq!(
            metrics(json!({"usage": {"prompt_tokens": 3}})),
            expected([("prompt_tokens", 3.0)])
        );
        assert_eq!(
            metrics(json!({"usage": {"prompt_tokens": u32::MAX, "completion_tokens": 1}})),
            expected([
                ("prompt_tokens", f64::from(u32::MAX)),
                ("completion_tokens", 1.0)
            ])
        );
    }

    #[test]
    fn unreported_and_invalid_counts_are_omitted() {
        assert!(metrics(json!({"id": "chatcmpl-1"})).is_empty());
        assert!(metrics(json!({"usage": null})).is_empty());
        assert_eq!(
            metrics(json!({
                "usage": {
                    "prompt_tokens": -1,
                    "completion_tokens": 1.5,
                    "total_tokens": u64::from(u32::MAX) + 1,
                    "reasoning_tokens": 2,
                    "completion_tokens_details": {}
                }
            })),
            HashMap::new()
        );
    }
}
