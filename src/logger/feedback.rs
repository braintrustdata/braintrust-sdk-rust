//! Feedback through the client's login: on exported spans and project logs.

use super::BraintrustClient;
use crate::error::BraintrustError;
use crate::feedback::{Feedback, FeedbackTarget};
use crate::log_queue::Credential;
use crate::span::SpanSubmitter;
use crate::span_components::SpanComponents;
use crate::types::ParentSpanInfo;

impl BraintrustClient {
    /// Log feedback on the row of an exported span, from `SpanHandle::export()`,
    /// using the logged-in credentials. The row may belong to an experiment or
    /// project logs. If the export names no project, as with an ingest key, the
    /// feedback goes to this client's default project.
    ///
    /// Scores, expected and tags are merged into the row without changing its
    /// span, root span or parents, and a comment is recorded as a comment on
    /// it; see [`Feedback`]. An unparseable export, an invalid score or
    /// feedback with nothing to record is rejected when this is called, and
    /// nothing from it is queued. Otherwise the completion resolves once all
    /// of the feedback's rows are admitted together.
    ///
    /// Ingest keys do not support feedback: the client warns once and drops it.
    pub fn log_span_feedback(
        &self,
        exported: &str,
        feedback: Feedback,
    ) -> crate::Completion<(), BraintrustError> {
        if self.inner.login_state.uses_ingest_key() {
            return crate::feedback::drop_unsupported();
        }
        let (components, row_id) = match super::exported_row(exported, true) {
            Ok(exported) => exported,
            Err(error) => return crate::Completion::rejected(error),
        };
        self.submit_feedback(feedback, row_id, Some(components), None)
    }

    /// Log feedback on a project-log row, by its row ID.
    pub(crate) fn log_project_feedback(
        &self,
        project_name: &str,
        id: &crate::RowId,
        feedback: Feedback,
    ) -> crate::Completion<(), BraintrustError> {
        if self.inner.login_state.uses_ingest_key() {
            return crate::feedback::drop_unsupported();
        }
        let parent = ParentSpanInfo::project_logs_by_name(project_name);
        self.submit_feedback(feedback, id.clone(), None, Some(parent))
    }

    fn submit_feedback(
        &self,
        feedback: Feedback,
        row_id: crate::RowId,
        span_components: Option<SpanComponents>,
        parent: Option<ParentSpanInfo>,
    ) -> crate::Completion<(), BraintrustError> {
        if let Err(error) = feedback.validate() {
            if let BraintrustError::InvalidScore(invalid) = &error {
                self.report_rejected(&crate::WriteError::InvalidScore(invalid.clone()));
            }
            return crate::Completion::rejected(error);
        }
        let reservation = match self.reserve_pending(feedback.row_count()) {
            Ok(reservation) => reservation,
            Err(error) => return crate::Completion::rejected(error),
        };
        let client = self.clone();
        crate::operation::submit(async move {
            let reservation = reservation
                .ok_or_else(|| BraintrustError::Background("missing pending capacity".into()))?;
            let (api_key, org_id, org_name) = reservation
                .wait(client.login_credentials(
                    "feedback requires login; use SpanHandle::log_feedback() with a span built from explicit credentials when skip_login is enabled",
                ))
                .await?;
            reservation.wait_turn().await?;
            crate::feedback::publish(&client, Some(reservation), || {
                let target = FeedbackTarget {
                    row_id,
                    org_id,
                    org_name,
                    project_name: client.inner.default_project.clone(),
                    span_components,
                };
                Ok((
                    Credential::token_value(api_key),
                    parent,
                    feedback.into_payloads(target),
                ))
            })
        })
    }
}
