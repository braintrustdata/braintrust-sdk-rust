//! Anthropic Messages usage.
use super::{count, usage_object, UsageMetrics};
use serde_json::{Map, Value};

/// Extract usage from an Anthropic Messages API response.
///
/// Anthropic's `input_tokens` excludes cache reads and cache writes, so they
/// are added back: `prompt_tokens` is input plus cache-read plus cache-creation
/// tokens, and `tokens` is `prompt_tokens + completion_tokens`. Both are
/// omitted when `input_tokens` is not reported, or when a reported count is
/// not a valid `u32`.
///
/// Cache writes are reported per TTL (`prompt_cache_creation_5m_tokens` and
/// `prompt_cache_creation_1h_tokens`) when the response includes the nested
/// `usage.cache_creation` breakdown; the aggregate
/// `prompt_cache_creation_tokens` is reported only when it does not. Returns
/// empty metrics when the response has no `usage` object.
pub fn extract_anthropic_usage(response: &Value) -> UsageMetrics {
    usage_object(response)
        .map(anthropic_usage)
        .unwrap_or_default()
}

fn anthropic_usage(usage: &Map<String, Value>) -> UsageMetrics {
    let completion_tokens = count(usage, "output_tokens");
    let cache_read = cache_count(Some(usage), "cache_read_input_tokens");
    let split = usage.get("cache_creation").and_then(Value::as_object);
    let creation_5m = cache_count(split, "ephemeral_5m_input_tokens");
    let creation_1h = cache_count(split, "ephemeral_1h_input_tokens");
    let has_split = !matches!((creation_5m, creation_1h), (Ok(None), Ok(None)));
    let creation_aggregate = if has_split {
        Ok(None)
    } else {
        cache_count(Some(usage), "cache_creation_input_tokens")
    };

    // Absent cache fields mean no cache activity, so they add nothing. A
    // reported but invalid count leaves the totals unknown, so they are omitted.
    let prompt_tokens = count(usage, "input_tokens").and_then(|input| {
        [cache_read, creation_aggregate, creation_5m, creation_1h]
            .into_iter()
            .try_fold(input, |total, term| match term {
                Ok(None) => Some(total),
                Ok(Some(tokens)) => total.checked_add(tokens),
                Err(InvalidCount) => None,
            })
    });
    let tokens =
        prompt_tokens.and_then(|prompt| completion_tokens.and_then(|c| prompt.checked_add(c)));

    UsageMetrics {
        prompt_tokens,
        completion_tokens,
        tokens,
        prompt_cached_tokens: cache_read.ok().flatten(),
        prompt_cache_creation_tokens: creation_aggregate.ok().flatten(),
        prompt_cache_creation_5m_tokens: creation_5m.ok().flatten(),
        prompt_cache_creation_1h_tokens: creation_1h.ok().flatten(),
        ..UsageMetrics::default()
    }
}

/// A cache count that was reported but is not a valid `u32`.
#[derive(Clone, Copy)]
struct InvalidCount;

/// A cache count that rolls into the totals: `Ok(None)` when it is not
/// reported, and `Err` when it is reported but not a valid `u32`.
fn cache_count(
    object: Option<&Map<String, Value>>,
    key: &str,
) -> Result<Option<u32>, InvalidCount> {
    match object.and_then(|object| object.get(key)) {
        None => Ok(None),
        Some(_) => object
            .and_then(|object| count(object, key))
            .map(Some)
            .ok_or(InvalidCount),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashMap;

    fn metrics(response: Value) -> HashMap<String, f64> {
        extract_anthropic_usage(&response).to_metrics()
    }

    fn expected<const N: usize>(entries: [(&str, f64); N]) -> HashMap<String, f64> {
        entries
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect()
    }

    // Shape of `test/llm_span/anthropic/messages.yaml`.
    #[test]
    fn uncached_usage_maps_to_canonical_metrics() {
        let response = json!({
            "usage": {
                "input_tokens": 14,
                "output_tokens": 9,
                "cache_read_input_tokens": 0,
                "cache_creation_input_tokens": 0,
                "service_tier": "standard"
            }
        });

        assert_eq!(
            metrics(response),
            expected([
                ("prompt_tokens", 14.0),
                ("completion_tokens", 9.0),
                ("tokens", 23.0),
                ("prompt_cached_tokens", 0.0),
                ("prompt_cache_creation_tokens", 0.0),
            ])
        );
    }

    // Shape of `test/llm_span/anthropic/prompt_caching_1h.yaml`: the TTL split
    // replaces the aggregate and is counted once in the totals.
    #[test]
    fn ttl_split_replaces_aggregate_and_rolls_into_totals() {
        let response = json!({
            "usage": {
                "input_tokens": 12,
                "output_tokens": 8,
                "cache_read_input_tokens": 100,
                "cache_creation_input_tokens": 1500,
                "cache_creation": {
                    "ephemeral_5m_input_tokens": 0,
                    "ephemeral_1h_input_tokens": 1500
                }
            }
        });

        assert_eq!(
            metrics(response),
            expected([
                ("prompt_tokens", 1612.0),
                ("completion_tokens", 8.0),
                ("tokens", 1620.0),
                ("prompt_cached_tokens", 100.0),
                ("prompt_cache_creation_5m_tokens", 0.0),
                ("prompt_cache_creation_1h_tokens", 1500.0),
            ])
        );
    }

    // Older API revisions report only the flat aggregate; no split is invented.
    #[test]
    fn aggregate_cache_creation_is_used_without_a_split() {
        let response = json!({
            "usage": {
                "input_tokens": 50,
                "output_tokens": 25,
                "cache_read_input_tokens": 30,
                "cache_creation_input_tokens": 5,
                "cache_creation": null
            }
        });

        assert_eq!(
            metrics(response),
            expected([
                ("prompt_tokens", 85.0),
                ("completion_tokens", 25.0),
                ("tokens", 110.0),
                ("prompt_cached_tokens", 30.0),
                ("prompt_cache_creation_tokens", 5.0),
            ])
        );
    }

    #[test]
    fn totals_are_omitted_without_input_tokens() {
        assert!(metrics(json!({"type": "message"})).is_empty());
        assert_eq!(
            metrics(json!({"usage": {"output_tokens": 4, "cache_read_input_tokens": 2}})),
            expected([("completion_tokens", 4.0), ("prompt_cached_tokens", 2.0)])
        );
        assert_eq!(
            metrics(json!({"usage": {"input_tokens": 4}})),
            expected([("prompt_tokens", 4.0)])
        );
        assert_eq!(
            metrics(json!({
                "usage": {"input_tokens": u32::MAX, "cache_read_input_tokens": 1}
            })),
            expected([("prompt_cached_tokens", 1.0)])
        );
    }

    #[test]
    fn invalid_cache_counts_omit_the_totals_they_belong_to() {
        let too_large = u64::from(u32::MAX) + 1;
        assert_eq!(
            metrics(json!({
                "usage": {
                    "input_tokens": 10,
                    "output_tokens": 5,
                    "cache_read_input_tokens": too_large
                }
            })),
            expected([("completion_tokens", 5.0)])
        );
        assert_eq!(
            metrics(json!({
                "usage": {
                    "input_tokens": 10,
                    "output_tokens": 5,
                    "cache_creation_input_tokens": 99,
                    "cache_creation": {
                        "ephemeral_5m_input_tokens": -1,
                        "ephemeral_1h_input_tokens": 3
                    }
                }
            })),
            expected([
                ("completion_tokens", 5.0),
                ("prompt_cache_creation_1h_tokens", 3.0),
            ])
        );
    }
}
