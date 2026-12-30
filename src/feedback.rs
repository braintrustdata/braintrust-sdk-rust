//! Feedback on an existing logged row, shared by experiments, project logs and spans.

use std::collections::HashMap;

use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::error::BraintrustError;
use crate::log_queue::Credential;
use crate::logger::pending_auth::Reservation;
use crate::span::SpanSubmitter;
use crate::span_components::SpanComponents;
use crate::types::{ParentSpanInfo, SpanPayload};

/// Who gave feedback. Recorded as the `_audit_source` of every feedback row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum FeedbackSource {
    /// Feedback from outside Braintrust, such as users of an application.
    #[default]
    External,
    /// Feedback given in the Braintrust app.
    App,
    /// Feedback given through the Braintrust API.
    Api,
}

impl FeedbackSource {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::External => "external",
            Self::App => "app",
            Self::Api => "api",
        }
    }
}

/// Feedback on an existing row of an experiment, project log or span.
///
/// Scores, expected and tags are merged into the row as an update attributed
/// to [`source`](FeedbackBuilder::source). The update leaves the row's span,
/// root span, parents and creation time unchanged. A comment is recorded as a
/// separate comment row that refers to the original row, so it shows as a
/// comment on it. Metadata describes the feedback itself, such as who gave it,
/// and is recorded as audit metadata on those rows, not as the row's metadata.
///
/// Feedback must include scores, an expected value, tags or a comment. Empty
/// maps and lists, an empty comment and a JSON null expected value count as
/// absent. Use `Feedback::builder()` to construct instances.
#[derive(bon::Builder, Clone, Debug, Default)]
#[builder(derive(Clone))]
#[non_exhaustive]
pub struct Feedback {
    #[builder(field)]
    pub(crate) scores: Option<HashMap<String, f64>>,
    #[builder(field)]
    pub(crate) metadata: Option<Map<String, Value>>,
    #[builder(field)]
    pub(crate) tags: Option<Vec<String>>,
    #[builder(into)]
    pub(crate) expected: Option<Value>,
    #[builder(into)]
    pub(crate) comment: Option<String>,
    /// Who gave the feedback. Defaults to [`FeedbackSource::External`].
    #[builder(default)]
    pub(crate) source: FeedbackSource,
}

/// The row feedback is about, and where its rows are sent.
pub(crate) struct FeedbackTarget {
    pub(crate) row_id: crate::RowId,
    pub(crate) org_id: String,
    pub(crate) org_name: Option<String>,
    /// Destination when no parent or exported span names one.
    pub(crate) project_name: Option<String>,
    /// Destination taken from an exported span.
    pub(crate) span_components: Option<SpanComponents>,
}

impl Feedback {
    /// Reject feedback with an invalid score or nothing to record, before
    /// anything is reserved or queued.
    pub(crate) fn validate(&self) -> Result<(), BraintrustError> {
        crate::score::check_all(self.scores.as_ref())?;
        if self.row_count() == 0 {
            return Err(BraintrustError::InvalidConfig(
                "feedback must include scores, expected, tags or a comment".into(),
            ));
        }
        Ok(())
    }

    /// Rows this feedback sends: an update, a comment, or both.
    pub(crate) fn row_count(&self) -> usize {
        usize::from(self.has_update()) + usize::from(self.comment_text().is_some())
    }

    fn has_update(&self) -> bool {
        self.scores
            .as_ref()
            .is_some_and(|scores| !scores.is_empty())
            || self.expected.as_ref().is_some_and(|value| !value.is_null())
            || self.tags.as_ref().is_some_and(|tags| !tags.is_empty())
    }

    fn comment_text(&self) -> Option<&str> {
        self.comment
            .as_deref()
            .filter(|comment| !comment.is_empty())
    }

    /// Build the update and comment rows, matching the other Braintrust SDKs.
    pub(crate) fn into_payloads(self, target: FeedbackTarget) -> Vec<SpanPayload> {
        let has_update = self.has_update();
        let comment = self.comment_text().map(str::to_owned);
        let mut audit = HashMap::new();
        if let Some(metadata) = self.metadata.filter(|metadata| !metadata.is_empty()) {
            audit.insert("_audit_metadata".to_owned(), Value::Object(metadata));
        }
        let row = |row_id: String, is_merge: bool, extra: HashMap<String, Value>| SpanPayload {
            row_id,
            created_at: None,
            position: None,
            is_merge,
            feedback: Some(self.source),
            span_components: target.span_components.clone(),
            org_id: target.org_id.clone(),
            org_name: target.org_name.clone(),
            project_name: target.project_name.clone(),
            input: None,
            output: None,
            expected: None,
            error: None,
            scores: None,
            metadata: None,
            metrics: None,
            tags: None,
            context: None,
            span_attributes: None,
            extra,
        };
        let mut payloads = Vec::with_capacity(2);
        if has_update {
            let mut update = row(target.row_id.to_string(), true, audit.clone());
            update.scores = self.scores.filter(|scores| !scores.is_empty());
            update.expected = self.expected.filter(|value| !value.is_null());
            update.tags = self.tags.filter(|tags| !tags.is_empty());
            payloads.push(update);
        }
        if let Some(text) = comment {
            let mut extra = audit;
            extra.insert("origin".to_owned(), json!({ "id": target.row_id.as_str() }));
            extra.insert("comment".to_owned(), json!({ "text": text }));
            payloads.push(row(Uuid::new_v4().to_string(), false, extra));
        }
        payloads
    }
}

/// Drop feedback logged with an ingest key, which may not write audit fields.
pub(crate) fn drop_unsupported() -> crate::Completion<(), BraintrustError> {
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        tracing::warn!("ingest keys do not support feedback; dropping it");
    });
    crate::Completion::finished(Ok(()))
}

/// Admit every row of one feedback call together, so it is queued whole or
/// not at all. `rows` runs once capacity is held.
pub(crate) fn publish<S: SpanSubmitter>(
    submitter: &S,
    reservation: Option<Reservation>,
    rows: impl FnOnce()
        -> Result<(Credential, Option<ParentSpanInfo>, Vec<SpanPayload>), BraintrustError>,
) -> Result<(), BraintrustError> {
    publish_with(
        submitter,
        reservation,
        || rows().map(|(credential, parent, payloads)| (credential, parent, payloads, ())),
        |()| {},
    )
}

/// [`publish`], also running `admitted` once every row is admitted. `rows`
/// returns a value that is held until then, such as a lock that keeps other
/// writes from being queued between the rows and `admitted`.
pub(crate) fn publish_with<S: SpanSubmitter, T>(
    submitter: &S,
    reservation: Option<Reservation>,
    rows: impl FnOnce() -> Result<
        (Credential, Option<ParentSpanInfo>, Vec<SpanPayload>, T),
        BraintrustError,
    >,
    admitted: impl FnOnce(T),
) -> Result<(), BraintrustError> {
    let submit = |capacity: Option<&mut crate::log_queue::engine::PendingCapacity>| {
        let (credential, parent, payloads, held) = rows()?;
        let writes = submitter.submit_group(credential, payloads, parent, capacity);
        if writes.iter().all(|write| write.submission().is_ok()) {
            admitted(held);
        }
        Ok::<_, BraintrustError>(writes)
    };
    let Some(reservation) = reservation else {
        let writes = submit(None)?;
        return match writes
            .iter()
            .find_map(|write| write.submission().as_ref().err())
        {
            Some(error) => Err(error.clone().into()),
            None => Ok(()),
        };
    };
    reservation.publish(|capacity| {
        let capacity = capacity
            .ok_or_else(|| BraintrustError::Background("missing pending capacity".into()))?;
        submit(Some(capacity))
    })
}

impl<S: feedback_builder::State> FeedbackBuilder<S> {
    /// Set multiple scores at once, replacing earlier ones.
    ///
    /// Each score must have a nonblank name and a finite value within `0..=1`.
    /// Feedback that breaks this rule is rejected as a whole with
    /// [`InvalidScore`](crate::InvalidScore), and nothing from it is queued.
    pub fn scores(mut self, scores: HashMap<String, f64>) -> Self {
        self.scores = Some(scores);
        self
    }

    /// Add a single score. It must have a nonblank name and a finite value
    /// within `0..=1`; see [`scores`](Self::scores).
    pub fn score(mut self, key: impl Into<String>, value: f64) -> Self {
        self.scores
            .get_or_insert_with(HashMap::new)
            .insert(key.into(), value);
        self
    }

    /// Set the feedback's audit metadata, such as who gave it.
    pub fn metadata(mut self, metadata: Map<String, Value>) -> Self {
        self.metadata = Some(metadata);
        self
    }

    /// Add a single audit metadata entry.
    pub fn metadata_entry(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.metadata
            .get_or_insert_with(Map::new)
            .insert(key.into(), value.into());
        self
    }

    /// Set multiple tags at once.
    pub fn tags(mut self, tags: Vec<String>) -> Self {
        self.tags = Some(tags);
        self
    }

    /// Add a single tag for categorization.
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.get_or_insert_with(Vec::new).push(tag.into());
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> FeedbackTarget {
        FeedbackTarget {
            row_id: "row".parse().unwrap(),
            org_id: "org".into(),
            org_name: None,
            project_name: None,
            span_components: None,
        }
    }

    #[test]
    fn builder_preserves_defaults_and_collection_updates() {
        let empty = Feedback::builder().build();
        assert!(empty.expected.is_none() && empty.scores.is_none() && empty.tags.is_none());
        assert_eq!(empty.source, FeedbackSource::External);
        let feedback = Feedback::builder()
            .score("old", 0.0)
            .scores(HashMap::from([("accuracy".into(), 0.5)]))
            .score("accuracy", 1.0)
            .metadata(Map::new())
            .metadata_entry("reviewed", true)
            .tags(vec!["first".into()])
            .tag("second")
            .expected(json!(null))
            .comment("review")
            .source(FeedbackSource::App)
            .build();
        assert_eq!(
            feedback.scores.unwrap(),
            HashMap::from([("accuracy".into(), 1.0)])
        );
        assert_eq!(feedback.metadata.unwrap()["reviewed"], true);
        assert_eq!(feedback.tags.unwrap(), ["first", "second"]);
        assert_eq!(feedback.expected, Some(Value::Null));
        assert_eq!(feedback.comment.as_deref(), Some("review"));
        assert_eq!(feedback.source, FeedbackSource::App);
    }

    #[test]
    fn empty_parts_count_as_absent() {
        let empty = Feedback::builder()
            .scores(HashMap::new())
            .tags(Vec::new())
            .expected(Value::Null)
            .comment("")
            .metadata_entry("user", "alice")
            .build();
        assert_eq!(empty.row_count(), 0);
        assert!(matches!(
            empty.validate(),
            Err(BraintrustError::InvalidConfig(_))
        ));
        assert!(Feedback::builder().build().validate().is_err());
    }

    #[test]
    fn rows_never_carry_trace_identity() {
        let payloads = Feedback::builder()
            .score("accuracy", 1.0)
            .comment("good")
            .build()
            .into_payloads(target());
        assert_eq!(payloads.len(), 2);
        assert!(payloads.iter().all(|payload| payload.position.is_none()));
        assert!(payloads
            .iter()
            .all(|payload| payload.feedback == Some(FeedbackSource::External)));
        assert!(payloads[0].is_merge && !payloads[1].is_merge);
        assert_ne!(payloads[1].row_id, "row");
    }
}
