//! Braintrust serialization and write completions, outside the run engine.
use super::{
    executor::{CaseRecording, EvalRecorder, ScorerOutcome},
    Case, DatasetVersionRef, EvalRecording, EvalResult,
};
use crate::{
    BraintrustClient, BraintrustError, Completion, DeliveryReceipt, Result, SpanHandle, SpanLog,
    SpanType, WriteError,
};
use async_trait::async_trait;
use serde::Serialize;
use serde_json::{Map, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

type Write = Completion<DeliveryReceipt, WriteError>;

pub(crate) struct BraintrustRecorder {
    client: BraintrustClient,
    project_name: Option<String>,
    experiment_name: String,
    metadata: Option<Map<String, Value>>,
    tags: Option<Vec<String>>,
    ready: Option<RecordingState>,
    /// Set when a case finds a recording failure, so the run stops reading
    /// cases without waiting for that case to finish.
    failed: Arc<AtomicBool>,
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
        tags: Option<Vec<String>>,
    ) -> Self {
        Self {
            client,
            project_name,
            experiment_name,
            metadata,
            tags,
            ready: None,
            failed: Arc::default(),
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
        if let Some(tags) = &self.tags {
            builder = builder.tags(tags.clone());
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
    /// Builds task and scorer spans beneath the case span.
    operations: Option<crate::SpanBuilder>,
    input: Option<Value>,
    expected: Option<Value>,
    initial_write: Write,
    failures: Vec<BraintrustError>,
    /// Operation span writes and failures, observed when the case finishes.
    pending: std::sync::Mutex<(Vec<Write>, Vec<BraintrustError>)>,
    /// The task output serialized for the task span, reused for the case span.
    output: std::sync::OnceLock<Option<Value>>,
    /// The recorder's failure flag.
    failed: Arc<AtomicBool>,
}
impl BraintrustCase {
    fn start_operation(&self, name: &str, span_type: SpanType) -> Option<SpanHandle> {
        let is_score = span_type == SpanType::Score;
        let builder = self.operations.clone()?.name(name).span_type(span_type);
        Some(if is_score {
            builder.purpose("scorer").build()
        } else {
            builder.build()
        })
    }
    fn finish_operation(&self, span: &SpanHandle, log: SpanLog, end_time: Option<f64>) {
        let logged = span.log(log);
        let ended = match end_time {
            Some(end_time) => span.end_with_time(end_time),
            None => span.end(),
        };
        let mut pending = self.pending.lock().unwrap();
        pending.0.push(logged);
        pending.0.push(ended);
    }
    fn serialize_late<T: Serialize>(&self, value: &T, field: &str) -> Option<Value> {
        let mut failures = Vec::new();
        let value = serialize(value, field, &mut failures);
        if !failures.is_empty() {
            self.failed.store(true, Ordering::Release);
        }
        self.pending.lock().unwrap().1.extend(failures);
        value
    }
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
impl<I, O, E> EvalRecorder<I, O, E> for BraintrustRecorder
where
    I: Serialize + Send + Sync + 'static,
    O: Serialize + Send + Sync + 'static,
    E: Serialize + Send + Sync + 'static,
{
    async fn prepare(&mut self, dataset: Option<&DatasetVersionRef>) -> Result<()> {
        self.initialize(dataset).await
    }
    async fn start(
        &self,
        _index: usize,
        case: &Case<I, E>,
    ) -> Result<Box<dyn CaseRecording<I, O, E>>> {
        let ready = self.ready.as_ref().ok_or_else(|| {
            BraintrustError::Background("evaluation recorder is not initialized".into())
        })?;
        let mut builder = ready
            .template
            .clone()
            .name("eval")
            .span_type(SpanType::Eval);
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
            .maybe_input(input.clone())
            .maybe_expected(expected.clone());
        if let Some(metadata) = &case.metadata {
            log = log.metadata(metadata.clone());
        }
        if let Some(tags) = &case.tags {
            log = log.tags(tags.clone());
        }
        let initial_write = span.log(log.build());
        let operations = match span
            .export()
            .and_then(|export| export.to_parent_span_info())
        {
            Ok(parent) => Some(ready.template.clone().parent_info(parent)),
            Err(error) => {
                failures.push(error);
                None
            }
        };
        if !failures.is_empty() {
            self.failed.store(true, Ordering::Release);
        }
        Ok(Box::new(BraintrustCase {
            span,
            operations,
            input,
            expected,
            initial_write,
            failures,
            pending: Default::default(),
            output: Default::default(),
            failed: self.failed.clone(),
        }))
    }
    fn target(&self) -> Option<EvalRecording> {
        self.ready.as_ref().map(|ready| ready.target.clone())
    }
    fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    async fn finish(&self) -> Vec<BraintrustError> {
        // Every owned case write and end has been observed before the executor
        // finalizes this recorder. The run summary is not a trace span.
        Vec::new()
    }
}
#[async_trait]
impl<I, O, E> CaseRecording<I, O, E> for BraintrustCase
where
    I: Serialize + Send + Sync,
    O: Serialize + Send + Sync,
    E: Serialize + Send + Sync,
{
    fn span(&self) -> Option<&SpanHandle> {
        Some(&self.span)
    }
    fn start_task(&self) -> Option<SpanHandle> {
        let span = self.start_operation("task", SpanType::Task)?;
        if let Some(input) = &self.input {
            let write = span.log(SpanLog::builder().input(input.clone()).build());
            self.pending.lock().unwrap().0.push(write);
        }
        Some(span)
    }
    fn finish_task(&self, span: &SpanHandle, outcome: std::result::Result<&O, &anyhow::Error>) {
        let (output, error) = match outcome {
            Ok(output) => (
                self.output
                    .get_or_init(|| self.serialize_late(output, "output"))
                    .clone(),
                None,
            ),
            Err(error) => (None, Some(Value::String(error.to_string()))),
        };
        let log = SpanLog::builder()
            .maybe_output(output)
            .maybe_error(error)
            .build();
        self.finish_operation(span, log, None);
    }
    fn start_scorer(&self, name: &str) -> Option<SpanHandle> {
        let span = self.start_operation(name, SpanType::Score)?;
        // Show what the scorer received, from values already serialized for
        // the case and task spans.
        let arguments: Map<String, Value> = [
            ("input", self.input.clone()),
            ("output", self.output.get().cloned().flatten()),
            ("expected", self.expected.clone()),
        ]
        .into_iter()
        .filter_map(|(key, value)| Some((key.to_owned(), value?)))
        .collect();
        let write = span.log(SpanLog::builder().input(Value::Object(arguments)).build());
        self.pending.lock().unwrap().0.push(write);
        Some(span)
    }
    fn finish_scorer(&self, span: &SpanHandle, outcome: ScorerOutcome<'_>) {
        // Scores are aggregated from the case span only; the scorer span shows
        // the values it contributed, with null for skipped scores.
        let output: Map<String, Value> = outcome
            .scores
            .iter()
            .map(|score| (score.name.clone(), score.score.into()))
            .collect();
        let metadata: Map<String, Value> = outcome
            .scores
            .iter()
            .filter_map(|score| {
                let metadata = score.metadata.clone()?;
                Some((score.name.clone(), Value::Object(metadata)))
            })
            .collect();
        let error = if outcome.errors.is_empty() {
            None
        } else {
            self.serialize_late(&outcome.errors, "scorer errors")
        };
        let mut log = SpanLog::builder()
            .output(Value::Object(output))
            .maybe_error(error);
        if !metadata.is_empty() {
            log = log.metadata(metadata);
        }
        self.finish_operation(span, log.build(), Some(outcome.end_time));
    }
    async fn finish(mut self: Box<Self>, result: &mut EvalResult<I, O, E>) -> Vec<BraintrustError> {
        match self.span.export() {
            Ok(export) => result.span_id = export.span_id,
            Err(error) => self.failures.push(error),
        }
        let output = match self.output.take() {
            Some(output) => output,
            None => result
                .output
                .as_ref()
                .and_then(|output| serialize(output, "output", &mut self.failures)),
        };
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
                    // A skipped score has no value to record.
                    .filter_map(|score| Some((score.name.clone(), score.score?)))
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
        let (operations, failures) = std::mem::take(&mut *self.pending.lock().unwrap());
        self.failures.extend(failures);
        let writes = [self.initial_write, final_write, end]
            .into_iter()
            .chain(operations);
        for outcome in futures::future::join_all(writes).await {
            if let Err(error) = outcome {
                self.failures.push(error.into());
            }
        }
        self.failures
    }
}
