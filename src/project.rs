use crate::{BraintrustClient, DroppedRows};

/// A lightweight project facade sharing the SDK service and its parent's credentials.
/// Clones observe the same scoped work. The parent client's flush includes this project.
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
    ) -> crate::Completion<(), crate::BraintrustError> {
        self.client.log_project_feedback(&self.name, id, feedback)
    }
    /// Wait for this handle's accepted project work, excluding sibling projects.
    #[must_use = "await or call blocking_wait to observe delivery"]
    pub fn flush(&self) -> crate::Completion<crate::FlushReport, crate::FlushError> {
        self.client.flush()
    }
    /// Dropped rows submitted through this project handle and its clones.
    pub fn dropped_rows(&self) -> DroppedRows {
        self.client.dropped_rows()
    }
}
impl std::ops::Deref for Project {
    type Target = BraintrustClient;
    fn deref(&self) -> &Self::Target {
        &self.client
    }
}
