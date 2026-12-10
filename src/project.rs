use std::sync::Arc;

use crate::{
    BraintrustClient, BraintrustError, DatasetBuilder, DroppedRows, ExperimentBuilder, SpanBuilder,
    TokenProvider,
};

/// A lightweight project facade sharing the SDK service and its parent's credentials.
///
/// Spans, experiments and datasets built through a project default to its
/// name, and its [`flush`](Self::flush) and [`shutdown`](Self::shutdown) cover
/// only the work submitted through it. Clones observe the same scoped work.
/// The parent client's flush includes this project.
///
/// For client operations without a project-scoped form, such as
/// [`BraintrustClient::log_rows`] or [`BraintrustClient::update_span`], use
/// [`client`](Self::client).
#[derive(Clone, Debug)]
pub struct Project {
    client: BraintrustClient,
    name: String,
}
impl Project {
    pub(crate) fn new(client: BraintrustClient, name: String) -> Self {
        Self { client, name }
    }

    /// The project name used for lazy resolution.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The client facade this project writes through.
    ///
    /// Its default project is this project, and writes through it count toward
    /// this project's flush, shutdown and dropped rows.
    pub fn client(&self) -> &BraintrustClient {
        &self.client
    }

    /// Create a span builder for this project using the logged-in credentials.
    ///
    /// See [`BraintrustClient::span_builder`].
    #[must_use = "await or call blocking_wait to obtain the result"]
    pub fn span_builder(&self) -> crate::Completion<SpanBuilder, BraintrustError> {
        self.client.span_builder()
    }

    /// Create a span builder for this project with an explicit token and organization.
    ///
    /// See [`BraintrustClient::span_builder_with_credentials`].
    pub fn span_builder_with_credentials(
        &self,
        token: impl Into<String>,
        org_id: impl Into<String>,
    ) -> SpanBuilder {
        self.client.span_builder_with_credentials(token, org_id)
    }

    /// Create a span builder for this project that resolves its token when spans are uploaded.
    ///
    /// See [`BraintrustClient::span_builder_with_token_provider`].
    pub fn span_builder_with_token_provider(
        &self,
        provider: Arc<dyn TokenProvider>,
        org_id: impl Into<String>,
    ) -> SpanBuilder {
        self.client
            .span_builder_with_token_provider(provider, org_id)
    }

    /// Create an experiment builder for this project using the logged-in credentials.
    ///
    /// See [`BraintrustClient::experiment_builder`].
    #[must_use = "await or call blocking_wait to obtain the result"]
    pub fn experiment_builder(&self) -> crate::Completion<ExperimentBuilder, BraintrustError> {
        self.client.experiment_builder()
    }

    /// Create an experiment builder for this project with an explicit token and organization.
    ///
    /// See [`BraintrustClient::experiment_builder_with_credentials`].
    pub fn experiment_builder_with_credentials(
        &self,
        token: impl Into<String>,
        org_id: impl Into<String>,
    ) -> ExperimentBuilder {
        self.client
            .experiment_builder_with_credentials(token, org_id)
    }

    /// Create a dataset builder for this project using the logged-in credentials.
    ///
    /// See [`BraintrustClient::dataset_builder`].
    #[must_use = "await or call blocking_wait to obtain the result"]
    pub fn dataset_builder(&self) -> crate::Completion<DatasetBuilder, BraintrustError> {
        self.client.dataset_builder()
    }

    /// Log feedback on a row of this project's logs, by its row ID, using the
    /// logged-in credentials.
    ///
    /// Scores, expected and tags are merged into the row without changing its
    /// span, root span or parents, and a comment is recorded as a comment on
    /// it; see [`Feedback`](crate::Feedback). Feedback with an invalid score
    /// or nothing to record is rejected when this is called, and nothing from
    /// it is queued. Otherwise the completion resolves once all of its rows
    /// are admitted together.
    pub fn log_feedback(
        &self,
        id: &crate::RowId,
        feedback: crate::Feedback,
    ) -> crate::Completion<(), BraintrustError> {
        self.client.log_project_feedback(&self.name, id, feedback)
    }

    /// Wait for this handle's accepted project work, excluding sibling projects.
    #[must_use = "await or call blocking_wait to observe delivery"]
    pub fn flush(&self) -> crate::Completion<crate::FlushReport, crate::FlushError> {
        self.client.flush()
    }

    /// Stop accepting writes through this project and wait for its accepted
    /// work, leaving the parent client and sibling projects running.
    ///
    /// See [`BraintrustClient::shutdown`].
    pub fn shutdown(
        &self,
        timeout: std::time::Duration,
    ) -> crate::Completion<crate::ShutdownReport, crate::ShutdownError> {
        self.client.shutdown(timeout)
    }

    /// Dropped rows submitted through this project handle and its clones.
    pub fn dropped_rows(&self) -> DroppedRows {
        self.client.dropped_rows()
    }
}
