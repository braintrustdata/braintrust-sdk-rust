//! Braintrust serialization and write completions, outside the run engine.
use super::{
    executor::{CaseRecording, EvalRecorder},
    Case, DatasetVersionRef, EvalRecording, EvalResult,
};
use crate::{
    BraintrustClient, BraintrustError, Completion, DeliveryReceipt, Result, SpanHandle, SpanLog,
    WriteError,
};
use async_trait::async_trait;
use serde::Serialize;
use serde_json::{Map, Value};

type Write = Completion<DeliveryReceipt, WriteError>;

pub(crate) struct BraintrustRecorder {
    client: BraintrustClient,
    project_name: Option<String>,
    experiment_name: String,
    metadata: Option<Map<String, Value>>,
    ready: Option<RecordingState>,
}
struct RecordingState {
    template: crate::SpanBuilder,
    target: EvalRecording,
    dataset: Option<DatasetVersionRef>,
}
impl BraintrustRecorder {
    pub fn new(
        client: BraintrustClient,
        project_name: Option<String>,
        experiment_name: String,
        metadata: Option<Map<String, Value>>,
    ) -> Self {
        Self {
            client,
            project_name,
            experiment_name,
            metadata,
            ready: None,
        }
    }
    async fn initialize(&mut self, dataset: Option<&DatasetVersionRef>) -> Result<()> {
        let mut builder = self
            .client
            .experiment_builder()
            .await?
            .experiment_name(self.experiment_name.clone());
        if let Some(project) = &self.project_name {
            builder = builder.project_name(project.clone());
        }
        if let Some(metadata) = &self.metadata {
            builder = builder.metadata(metadata.clone());
        }
        if let Some(dataset) = dataset {
            builder = builder.dataset_id(dataset.dataset_id.clone());
            if let Some(version) = &dataset.version {
                builder = builder.dataset_version(version.clone());
            }
        }
        let experiment = builder
            .build()
            .map_err(|error| BraintrustError::InvalidConfig(error.to_string()))?;
        let resolved = experiment.ensure_registered().await?;
        let target = EvalRecording {
            project_id: resolved.project_id.clone(),
            experiment_id: resolved.experiment_id.clone(),
            experiment_name: resolved.experiment_name.clone(),
        };
        let template = experiment.start_span().await?;
        self.ready = Some(RecordingState {
            template,
            target,
            dataset: dataset.cloned(),
        });
        Ok(())
    }
}

struct BraintrustCase {
    span: SpanHandle,
    initial_write: Write,
    failures: Vec<BraintrustError>,
}
fn serialize<T: Serialize>(
    value: &T,
    field: &str,
    failures: &mut Vec<BraintrustError>,
) -> Option<Value> {
    match serde_json::to_value(value) {
        Ok(value) => Some(value),
        Err(error) => {
            failures.push(BraintrustError::Background(format!(
                "failed to serialize evaluation {field}: {error}"
            )));
            None
        }
    }
}
#[async_trait]
impl<I: Serialize + Send + Sync + 'static, O: Serialize + Send + Sync + 'static> EvalRecorder<I, O>
    for BraintrustRecorder
{
    async fn prepare(&mut self, dataset: Option<&DatasetVersionRef>) -> Result<()> {
        self.initialize(dataset).await
    }
    async fn start(&self, index: usize, case: &Case<I, O>) -> Result<Box<dyn CaseRecording<I, O>>> {
        let ready = self.ready.as_ref().ok_or_else(|| {
            BraintrustError::Background("evaluation recorder is not initialized".into())
        })?;
        let mut builder = ready.template.clone().name(format!("case-{}", index + 1));
        // Match the dataset object-reference contract: both row identity and row
        // transaction are required. The selected dataset version is run metadata,
        // not a substitute for a particular record's transaction.
        if let (Some(dataset), Some(id), Some(xact_id)) = (
            &ready.dataset,
            case.id.as_ref().filter(|id| !id.is_empty()),
            case.xact_id.as_ref().filter(|id| !id.is_empty()),
        ) {
            builder = builder.dataset_record_origin(crate::types::DatasetRecordOrigin {
                object_id: dataset.dataset_id.clone(),
                id: id.clone(),
                xact_id: xact_id.clone(),
                created: case.created.clone(),
            });
        }
        let span = builder.build();
        let mut failures = Vec::new();
        let input = serialize(&case.input, "input", &mut failures);
        let expected = case
            .expected
            .as_ref()
            .and_then(|expected| serialize(expected, "expected", &mut failures));
        let mut log = SpanLog::builder()
            .name(format!("case-{}", index + 1))
            .maybe_input(input)
            .maybe_expected(expected);
        if let Some(metadata) = &case.metadata {
            log = log.metadata(metadata.clone());
        }
        if let Some(tags) = &case.tags {
            log = log.tags(tags.clone());
        }
        let initial_write = span.log(log.build());
        Ok(Box::new(BraintrustCase {
            span,
            initial_write,
            failures,
        }))
    }
    fn target(&self) -> Option<EvalRecording> {
        self.ready.as_ref().map(|ready| ready.target.clone())
    }

    async fn finish(&self) -> Vec<BraintrustError> {
        // Every owned case write and end has been observed before the executor
        // finalizes this recorder. The run summary is not a trace span.
        Vec::new()
    }
}
#[async_trait]
impl<I: Serialize + Send + Sync, O: Serialize + Send + Sync> CaseRecording<I, O>
    for BraintrustCase
{
    fn span(&self) -> Option<&SpanHandle> {
        Some(&self.span)
    }
    async fn finish(mut self: Box<Self>, result: &mut EvalResult<I, O>) -> Vec<BraintrustError> {
        match self.span.export() {
            Ok(export) => result.span_id = export.span_id,
            Err(error) => self.failures.push(error),
        }
        let output = result
            .output
            .as_ref()
            .and_then(|output| serialize(output, "output", &mut self.failures));
        let error = if result.errors.is_empty() {
            None
        } else {
            serialize(&result.errors, "case errors", &mut self.failures)
        };
        let mut log = SpanLog::builder()
            .maybe_output(output)
            .maybe_error(error)
            .scores(
                result
                    .scores
                    .iter()
                    .map(|score| (score.name.clone(), score.score))
                    .collect(),
            );
        if let Some(metadata) = &result.metadata {
            log = log.metadata(metadata.clone());
        }
        if let Some(tags) = &result.tags {
            log = log.tags(tags.clone());
        }
        let final_write = self.span.log(log.build());
        let end = self.span.end();
        // Observe every completion, even if serialization or an earlier write
        // failed. The owned computation result is never discarded here.
        for outcome in [self.initial_write.await, final_write.await, end.await] {
            if let Err(error) = outcome {
                self.failures.push(error.into());
            }
        }
        self.failures
    }
}
