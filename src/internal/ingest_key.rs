//! Uploads with ingest keys: row filtering, single-attempt requests and pauses.
//!
//! Ingest keys can run on many devices at once, so nothing is ever retried or
//! split. A failed request loses its rows.
use crate::api::ingest_key::IngestKey;
use crate::error::{BraintrustError, Result};
use crate::internal::ingest::EncodedBatch;
use crate::internal::request::REQUEST_GUARD;
use crate::types::GLOBAL_LOG_ID;
use reqwest::header::{HeaderMap, AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER};
use reqwest::StatusCode;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

pub(crate) const MAX_BATCH_ITEMS: usize = 1000;
pub(crate) const MAX_BATCH_BYTES: usize = 5 * 1024 * 1024;

/// The pause after a rejected key or origin when the server suggests none.
const REJECTED_PAUSE: Duration = Duration::from_secs(60);
/// Stands in for pauses too long to represent.
const LONGEST_PAUSE: Duration = Duration::from_secs(60 * 60 * 24 * 365);

/// The data plane rejects a whole batch if any row sets one of these fields,
/// even to null.
const BLOCKED_FIELDS: [&str; 18] = [
    "project_id",
    "experiment_id",
    "dataset_id",
    "prompt_session_id",
    "function_data",
    "comment",
    "comments",
    "_is_standalone_comment",
    "audit_data",
    "_self_audit_data",
    "user_id",
    "_audit_source",
    "_audit_metadata",
    "_bt_internal_override_pagination_key",
    "_bt_internal_override_xact_id",
    "_async_scoring_state",
    "_async_scoring_control",
    "_row_ref",
];

/// Remove the fields an ingest key may not write and target its project logs.
pub(crate) fn sanitize_row(row: &mut Map<String, Value>) {
    for field in BLOCKED_FIELDS {
        row.remove(field);
    }
    row.insert("log_id".into(), GLOBAL_LOG_ID.into());
}

/// When each rejected key may send again.
#[derive(Default)]
struct Pauses(HashMap<IngestKey, Instant>);

impl Pauses {
    fn contains(&mut self, key: &IngestKey, now: Instant) -> bool {
        self.0.retain(|_, until| *until > now);
        self.0.contains_key(key)
    }

    /// Pause `key`, keeping a later deadline that another response set.
    fn extend(&mut self, key: &IngestKey, now: Instant, delay: Duration) {
        let until = now + delay.min(LONGEST_PAUSE);
        self.0
            .entry(key.clone())
            .and_modify(|old| *old = (*old).max(until))
            .or_insert(until);
    }
}

/// Shared by the whole process, so every client using a key pauses together.
static PAUSES: LazyLock<Mutex<Pauses>> = LazyLock::new(Mutex::default);

pub(crate) fn is_paused(key: &IngestKey) -> bool {
    PAUSES.lock().unwrap().contains(key, Instant::now())
}

fn pause(key: &IngestKey, status: StatusCode, delay: Duration) {
    if delay.is_zero() {
        return;
    }
    PAUSES.lock().unwrap().extend(key, Instant::now(), delay);
    tracing::warn!(
        endpoint = %key.endpoint(),
        %status,
        ?delay,
        "ingest key request rejected, dropping its logs until the pause ends"
    );
}

/// Send a batch with a single request, dropping it instead while the key is
/// paused. `sent` is set once the request may have reached the server.
pub(crate) async fn send(
    client: &reqwest::Client,
    key: &IngestKey,
    batch: &EncodedBatch,
    sent: &AtomicBool,
) -> Result<()> {
    // Held until the response's pause is recorded, so requests waiting for this
    // slot see it.
    let _permit = crate::scheduler::shared().acquire().await;
    if REQUEST_GUARD.try_with(|guard| guard.check()) == Ok(false) {
        return Err(BraintrustError::Background(
            "delivery batch cancelled".into(),
        ));
    }
    if is_paused(key) {
        return Err(BraintrustError::Background(
            "the ingest key is paused after a rejected request".into(),
        ));
    }
    sent.store(true, Ordering::Release);
    // Browsers only allow these headers on requests with ingest keys.
    let response = client
        .post(key.endpoint().clone())
        .header(AUTHORIZATION, key.authorization())
        .header(CONTENT_TYPE, "application/json")
        .body(batch.data.clone())
        .send()
        .await
        .map_err(crate::HttpError::new)?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    // Pause before reading the body, which can be slow.
    let retry_after = retry_after(response.headers());
    if let Some(delay) = retry_after {
        pause(key, status, delay);
    } else if status == StatusCode::UNAUTHORIZED {
        pause(key, status, REJECTED_PAUSE);
    }
    let message = response.text().await.unwrap_or_default();
    if retry_after.is_none() && status == StatusCode::FORBIDDEN && origin_not_allowed(&message) {
        pause(key, status, REJECTED_PAUSE);
    }
    Err(BraintrustError::Api {
        status: status.as_u16(),
        message,
    })
}

fn origin_not_allowed(body: &str) -> bool {
    serde_json::from_str::<Value>(body).is_ok_and(|body| body["reason"] == "origin_not_allowed")
}

/// How long a valid `Retry-After` asks to wait, as seconds or an HTTP date.
fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        // Only overflow can fail here.
        return Some(value.parse().map_or(LONGEST_PAUSE, Duration::from_secs));
    }
    let obsolete = |format| {
        chrono::NaiveDateTime::parse_from_str(value, format)
            .ok()
            .map(|date| date.and_utc())
    };
    let until = chrono::DateTime::parse_from_rfc2822(value)
        .ok()
        .map(|date| date.to_utc())
        .or_else(|| obsolete("%A, %d-%b-%y %H:%M:%S GMT"))
        .or_else(|| obsolete("%a %b %e %H:%M:%S %Y"))?;
    // A date in the past needs no wait.
    Some(
        (until - chrono::Utc::now())
            .to_std()
            .unwrap_or(Duration::ZERO),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key(token: &str) -> IngestKey {
        IngestKey::parse(&format!("https://bt-ik-{token}@example.com/ingest"))
            .unwrap()
            .unwrap()
    }

    fn parse(value: &str) -> Option<Duration> {
        let headers = HeaderMap::from_iter([(RETRY_AFTER, value.parse().unwrap())]);
        retry_after(&headers)
    }

    #[test]
    fn retry_after_accepts_seconds_and_every_http_date_format() {
        assert_eq!(parse("15"), Some(Duration::from_secs(15)));
        assert_eq!(parse("0"), Some(Duration::ZERO));
        assert_eq!(parse(&"9".repeat(40)), Some(LONGEST_PAUSE));
        let date = chrono::Utc::now() + Duration::from_secs(120);
        for format in [
            "%a, %d %b %Y %H:%M:%S GMT",
            "%A, %d-%b-%y %H:%M:%S GMT",
            "%a %b %e %H:%M:%S %Y",
        ] {
            let delay = parse(&date.format(format).to_string()).expect(format);
            assert!(
                (118..=120).contains(&delay.as_secs()),
                "{format}: {delay:?}"
            );
        }
        assert_eq!(parse("Sun, 06 Nov 1994 08:49:37 GMT"), Some(Duration::ZERO));
        for invalid in ["", "-1", "+5", "1.5", "soon"] {
            assert_eq!(parse(invalid), None, "{invalid}");
        }
        assert_eq!(retry_after(&HeaderMap::new()), None);
    }

    #[test]
    fn a_pause_covers_one_key_and_is_never_shortened() {
        let (a, b) = (key("a"), key("b"));
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut pauses = Pauses::default();
        pauses.extend(&a, start, Duration::from_secs(60));
        pauses.extend(&a, at(5), Duration::from_secs(10));
        assert!(!pauses.contains(&b, at(5)));
        assert!(pauses.contains(&a, at(59)));
        assert!(!pauses.contains(&a, at(60)));
        pauses.extend(&b, at(60), Duration::MAX);
        assert!(pauses.contains(&b, at(61)));
    }

    #[test]
    fn only_top_level_blocked_fields_are_removed() {
        let mut row = json!({
            "id": "row", "span_id": "span", "root_span_id": "root", "span_parents": ["parent"],
            "log_id": "x", "user_id": null, "metadata": {"user_id": "user", "project_id": "p"},
        });
        for field in BLOCKED_FIELDS {
            row[field] = Value::Null;
        }
        let row = row.as_object_mut().unwrap();
        sanitize_row(row);
        assert_eq!(
            Value::Object(row.clone()),
            json!({
                "id": "row", "span_id": "span", "root_span_id": "root", "span_parents": ["parent"],
                "log_id": "g", "metadata": {"user_id": "user", "project_id": "p"},
            })
        );
    }
}
