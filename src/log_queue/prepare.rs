//! Span routing and construction of logs3 rows.
use super::{core::QueueSettings, credential::Credential, observation::DeliveryError};
use crate::span_components::{project_logs_identifier, ProjectLogsIdentifier};
use crate::types::{
    LogDestination, Logs3Row, ParentSpanInfo, ParentSpanRepr, SpanObjectType, SpanPayload,
};
use anyhow::{anyhow, Result};
use tokio::sync::OnceCell;

#[derive(Clone, Eq, Hash, PartialEq)]
pub(super) enum Destination {
    Known(LogDestination),
    ProjectName(String),
}

impl Destination {
    /// The destination a span names. Project logs exported with an ingest key
    /// name no project, so they go to `own_project`.
    fn from_span(
        kind: SpanObjectType,
        id: Option<&str>,
        metadata: Option<&serde_json::Map<String, serde_json::Value>>,
        own_project: impl FnOnce() -> Result<Self>,
    ) -> Result<Self> {
        let known = match kind {
            SpanObjectType::Experiment => LogDestination::experiment(
                id.ok_or_else(|| anyhow!("experiment span is missing object_id"))?,
            ),
            SpanObjectType::PlaygroundLogs => LogDestination::playground_logs(
                id.ok_or_else(|| anyhow!("playground span is missing object_id"))?,
            ),
            SpanObjectType::ProjectLogs => match project_logs_identifier(id, metadata) {
                Some(ProjectLogsIdentifier::ObjectId(id)) => LogDestination::project_logs(id),
                Some(ProjectLogsIdentifier::ProjectName(name)) => {
                    return Ok(Self::ProjectName(name))
                }
                None => return own_project(),
            },
        };
        Ok(Self::Known(known))
    }
}

pub(super) struct SpanRoute {
    pub destination: Destination,
}

impl SpanRoute {
    pub fn new(
        credential: &Credential,
        payload: &SpanPayload,
        parent: Option<&ParentSpanInfo>,
    ) -> Result<Self> {
        if credential.ingest_key().is_some() {
            // The key selects the project. Parents only place the span in a trace.
            return Ok(Self {
                destination: Destination::Known(LogDestination::ingest_key()),
            });
        }
        let own_project = || {
            payload
                .project_name
                .clone()
                .map(Destination::ProjectName)
                .ok_or_else(|| {
                    anyhow!("no destination: either parent_info or project_name required")
                })
        };
        if let Some(span) = &payload.span_components {
            return Ok(Self {
                destination: Destination::from_span(
                    span.object_type,
                    span.object_id.as_deref(),
                    span.compute_object_metadata_args.as_ref(),
                    own_project,
                )?,
            });
        }
        let destination = match parent.map(ParentSpanInfo::repr) {
            Some(ParentSpanRepr::FullSpan {
                object_type,
                object_id,
                compute_object_metadata_args,
                ..
            }) => Destination::from_span(
                *object_type,
                object_id.as_deref(),
                compute_object_metadata_args.as_ref(),
                own_project,
            )?,
            Some(ParentSpanRepr::Experiment { object_id }) => {
                Destination::Known(LogDestination::experiment(object_id))
            }
            Some(ParentSpanRepr::Dataset { object_id }) => {
                Destination::Known(LogDestination::dataset(object_id))
            }
            Some(ParentSpanRepr::ProjectLogs { object_id }) => {
                Destination::Known(LogDestination::project_logs(object_id))
            }
            Some(ParentSpanRepr::PlaygroundLogs { object_id }) => {
                Destination::Known(LogDestination::playground_logs(object_id))
            }
            Some(ParentSpanRepr::ProjectName {
                project_name: Some(project_name),
            }) => Destination::ProjectName(project_name.clone()),
            Some(ParentSpanRepr::ProjectName { project_name: None }) | None => own_project()?,
        };
        Ok(Self { destination })
    }

    async fn into_row<E>(
        self,
        payload: SpanPayload,
        resolve: impl AsyncFnOnce(&str, Option<&str>, &str) -> Result<String, E>,
    ) -> Result<Logs3Row, E> {
        let destination = match self.destination {
            Destination::Known(destination) => destination,
            Destination::ProjectName(name) => LogDestination::project_logs(
                resolve(&payload.org_id, payload.org_name.as_deref(), &name).await?,
            ),
        };
        Ok(Self::build_row(payload, destination))
    }

    /// A rejected row can be written for debugging without resolving a project name.
    pub fn into_known_row(self, payload: SpanPayload) -> Option<Logs3Row> {
        let Destination::Known(destination) = self.destination else {
            return None;
        };
        Some(Self::build_row(payload, destination))
    }

    fn build_row(payload: SpanPayload, destination: LogDestination) -> Logs3Row {
        // A row-only write must leave the row's trace identity and creation
        // time as they are, so it sends none of them.
        let (span_id, root_span_id, span_parents, created) = match payload.position {
            Some(position) => (
                Some(position.span_id.into()),
                Some(position.root_span_id.into()),
                position
                    .span_parents
                    .map(|parents| parents.into_iter().map(String::from).collect()),
                Some(payload.created_at.unwrap_or_else(chrono::Utc::now)),
            ),
            None => (None, None, None, (!payload.is_merge).then(chrono::Utc::now)),
        };
        Logs3Row {
            id: payload.row_id,
            is_merge: payload.is_merge.then_some(true),
            merge_paths: None,
            span_id,
            root_span_id,
            span_parents,
            destination,
            org_id: payload.org_id,
            org_name: payload.org_name,
            input: payload.input,
            output: payload.output,
            expected: payload.expected,
            error: payload.error,
            scores: payload.scores,
            metadata: payload.metadata,
            metrics: payload.metrics,
            tags: payload.tags,
            context: payload.context,
            span_attributes: payload.span_attributes,
            extra: payload.extra,
            created,
            xact_id: None,
            object_delete: None,
            audit_source: Some(
                payload
                    .feedback
                    .map_or("api", crate::FeedbackSource::as_str)
                    .into(),
            ),
        }
    }
}

pub(super) type ProjectResolution = OnceCell<Result<String, DeliveryError>>;

impl QueueSettings {
    pub(super) async fn prepare_span(
        &self,
        credential: &Credential,
        token: &str,
        payload: SpanPayload,
        parent_info: Option<ParentSpanInfo>,
        project: &ProjectResolution,
    ) -> Result<Logs3Row, DeliveryError> {
        SpanRoute::new(credential, &payload, parent_info.as_ref())
            .map_err(DeliveryError::new)?
            .into_row(payload, async |org_id, org_name, name| {
                // A job has at most one unresolved project name. Reuse its
                // result for each row, including a failed registration.
                project
                    .get_or_init(|| async {
                        self.ensure_project_id(token, org_id, org_name, name)
                            .await
                            .map_err(DeliveryError::new)
                    })
                    .await
                    .clone()
            })
            .await
    }

    /// Ensure a project ID is available for the given project name, registering
    /// it via the API if it is not yet cached.
    ///
    async fn ensure_project_id(
        &self,
        token: &str,
        org_id: &str,
        org_name: Option<&str>,
        project_name: &str,
    ) -> Result<String> {
        let app_url_key = self.app_url.to_string();
        let org = crate::resolution::OrgIdentity::new(org_id, org_name, token);
        let scope = crate::scheduler::Scope::new(app_url_key.clone(), org.scope_key());
        let entry = crate::resolution::project(&app_url_key, org, project_name);
        // Bounded by the retry budget and request timeouts, not a deadline, so
        // registration can wait out a 429 cooldown.
        let resolve = entry.get_or_try_init(|| async {
            let mut request = crate::api::ProjectRegisterRequest::new(project_name.to_owned());
            request.org_id = (!org_id.is_empty()).then(|| org_id.to_owned());
            request.org_name = org_name.map(str::to_owned);

            let client = crate::http::api_client(
                &self.client.client(),
                self.api_url.as_str(),
                self.app_url.as_str(),
                token,
                org_name,
            )?;
            // Registration shares the upload scheduler, so it waits out 429
            // cooldowns, counts against request concurrency, and retries
            // transient failures instead of dropping the span on the first one.
            let retries = self.config.num_retries();
            let register_response = crate::internal::request::scheduled(scope, retries, || {
                client.register_project(&request)
            })
            .await?
            .into_inner();

            Ok::<_, anyhow::Error>(register_response.project.id)
        });
        resolve.await.cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credential() -> Credential {
        Credential::token_value("token".into())
    }

    fn payload() -> SpanPayload {
        SpanPayload {
            row_id: "row".into(),
            position: Some(crate::types::SpanPosition {
                span_id: "child".parse().unwrap(),
                root_span_id: "root".parse().unwrap(),
                span_parents: Some(vec!["parent".parse().unwrap()]),
            }),
            created_at: None,
            is_merge: false,
            feedback: None,
            span_components: None,
            org_id: "org".into(),
            org_name: None,
            project_name: None,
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
            extra: Default::default(),
        }
    }

    fn parent(metadata: serde_json::Value) -> ParentSpanInfo {
        ParentSpanInfo::span(
            SpanObjectType::ProjectLogs,
            "parent".parse().unwrap(),
            "root".parse().unwrap(),
        )
        .compute_object_metadata_args(metadata.as_object().unwrap().clone())
        .build()
    }

    #[test]
    fn rejected_span_uses_metadata_project_id_and_preserves_its_ancestry() {
        let payload = payload();
        let parent = parent(serde_json::json!({"project_id": "project", "project_name": "name"}));
        let row = SpanRoute::new(&credential(), &payload, Some(&parent))
            .unwrap()
            .into_known_row(payload)
            .expect("metadata supplies a usable project ID");
        assert_eq!(row.destination.project_id(), Some("project"));
        assert_eq!(row.span_id.as_deref(), Some("child"));
        assert_eq!(row.root_span_id.as_deref(), Some("root"));
        assert_eq!(row.span_parents, Some(vec!["parent".into()]));
    }

    #[test]
    fn rejected_span_with_only_a_project_name_has_no_debug_row() {
        let payload = payload();
        let parent = parent(serde_json::json!({"project_name": "name"}));
        assert!(SpanRoute::new(&credential(), &payload, Some(&parent))
            .unwrap()
            .into_known_row(payload)
            .is_none());
    }
}
