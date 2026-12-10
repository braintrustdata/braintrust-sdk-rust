use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use serde_repr::{Deserialize_repr, Serialize_repr};
use std::fmt;

use crate::span_components::SpanComponents;

pub const LOGS_API_VERSION: u8 = 2;

/// The type of span object, serialized as its integer representation for wire compatibility.
#[derive(Debug, Clone, Copy, Serialize_repr, Deserialize_repr, PartialEq, Eq)]
#[repr(u8)]
#[non_exhaustive]
pub enum SpanObjectType {
    Experiment = 1,
    ProjectLogs = 2,
    PlaygroundLogs = 3,
}

impl SpanObjectType {
    pub fn as_str(self) -> &'static str {
        match self {
            SpanObjectType::Experiment => "experiment",
            SpanObjectType::ProjectLogs => "project_logs",
            SpanObjectType::PlaygroundLogs => "playground_logs",
        }
    }

    pub fn from_u8(value: u8) -> Option<Self> {
        Self::try_from(value).ok()
    }
}

impl fmt::Display for SpanObjectType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error returned when an invalid u8 value is converted to SpanObjectType.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidSpanObjectType(pub u8);

impl fmt::Display for InvalidSpanObjectType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid SpanObjectType value: {}", self.0)
    }
}

impl std::error::Error for InvalidSpanObjectType {}

impl TryFrom<u8> for SpanObjectType {
    type Error = InvalidSpanObjectType;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(SpanObjectType::Experiment),
            2 => Ok(SpanObjectType::ProjectLogs),
            3 => Ok(SpanObjectType::PlaygroundLogs),
            _ => Err(InvalidSpanObjectType(value)),
        }
    }
}

/// The type of span.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SpanType {
    #[default]
    Llm,
    Score,
    Function,
    Eval,
    Task,
    Tool,
    Automation,
    Facet,
    Preprocessor,
}

/// Span attributes with typed known fields and passthrough for extras.
///
/// Uses `#[serde(flatten)]` to serialize/deserialize unknown fields into the
/// `extra` map, matching the TS SDK's `.passthrough()` behavior.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct SpanAttributes {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub span_type: Option<SpanType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    /// Catch-all for additional fields (passthrough behavior).
    #[serde(flatten, skip_serializing_if = "HashMap::is_empty")]
    pub extra: HashMap<String, Value>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct SpanEventData {
    pub input: Option<Value>,
    pub output: Option<Value>,
    pub expected: Option<Value>,
    pub error: Option<Value>,
    pub scores: Option<HashMap<String, f64>>,
    pub metadata: Option<Map<String, Value>>,
    pub metrics: Option<HashMap<String, f64>>,
    pub tags: Option<Vec<String>>,
    pub context: Option<Value>,
    pub span_attributes: Option<SpanAttributes>,
    pub extra: HashMap<String, Value>,
}

impl SpanEventData {
    pub fn apply_propagated_event(&mut self, propagated_event: &Map<String, Value>) {
        let mut event = self.to_event_map();
        merge_event_maps(&mut event, propagated_event);
        self.apply_merged_event_map(event);
    }

    fn to_event_map(&self) -> Map<String, Value> {
        let mut event = Map::new();

        if let Some(input) = &self.input {
            event.insert("input".to_string(), input.clone());
        }
        if let Some(output) = &self.output {
            event.insert("output".to_string(), output.clone());
        }
        if let Some(expected) = &self.expected {
            event.insert("expected".to_string(), expected.clone());
        }
        if let Some(error) = &self.error {
            event.insert("error".to_string(), error.clone());
        }
        if let Some(scores) = &self.scores {
            event.insert("scores".to_string(), numeric_map_to_value(scores));
        }
        if let Some(metadata) = &self.metadata {
            event.insert("metadata".to_string(), Value::Object(metadata.clone()));
        }
        if let Some(metrics) = &self.metrics {
            event.insert("metrics".to_string(), numeric_map_to_value(metrics));
        }
        if let Some(tags) = &self.tags {
            event.insert(
                "tags".to_string(),
                Value::Array(tags.iter().cloned().map(Value::String).collect()),
            );
        }
        if let Some(context) = &self.context {
            event.insert("context".to_string(), context.clone());
        }
        if let Some(span_attributes) = &self.span_attributes {
            if let Ok(value) = serde_json::to_value(span_attributes) {
                event.insert("span_attributes".to_string(), value);
            }
        }
        event.extend(self.extra.clone());
        event
    }

    fn apply_merged_event_map(&mut self, mut event: Map<String, Value>) {
        self.input = event.remove("input");
        self.output = event.remove("output");
        self.expected = event.remove("expected");
        self.error = event.remove("error");
        self.scores = event.remove("scores").and_then(parse_numeric_map);
        self.metadata = event.remove("metadata").and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        });
        self.metrics = event.remove("metrics").and_then(parse_numeric_map);
        self.tags = event.remove("tags").and_then(parse_string_array);
        self.context = event.remove("context");
        self.span_attributes = event
            .remove("span_attributes")
            .and_then(|value| serde_json::from_value(value).ok());
        self.extra = HashMap::from_iter(event);
    }
}

fn numeric_map_to_value(map: &HashMap<String, f64>) -> Value {
    Value::Object(Map::from_iter(
        map.iter()
            .map(|(key, value)| (key.clone(), Value::from(*value))),
    ))
}

fn parse_numeric_map(value: Value) -> Option<HashMap<String, f64>> {
    match value {
        Value::Object(map) => Some(HashMap::from_iter(
            map.into_iter()
                .filter_map(|(key, value)| value.as_f64().map(|number| (key, number))),
        )),
        _ => None,
    }
}

fn parse_string_array(value: Value) -> Option<Vec<String>> {
    match value {
        Value::Array(values) => Some(
            values
                .into_iter()
                .filter_map(|value| value.as_str().map(ToString::to_string))
                .collect(),
        ),
        _ => None,
    }
}

fn merge_event_maps(merge_into: &mut Map<String, Value>, merge_from: &Map<String, Value>) {
    for (key, merge_from_value) in merge_from {
        match (merge_into.get_mut(key), merge_from_value) {
            (Some(Value::Object(merge_into_object)), Value::Object(merge_from_object)) => {
                merge_event_maps(merge_into_object, merge_from_object);
            }
            (Some(Value::Array(merge_into_array)), Value::Array(merge_from_array))
                if key == "tags" =>
            {
                for item in merge_from_array {
                    if !merge_into_array.iter().any(|existing| existing == item) {
                        merge_into_array.push(item.clone());
                    }
                }
            }
            _ => {
                merge_into.insert(key.clone(), merge_from_value.clone());
            }
        }
    }
}

/// The `log_id` used for regular (non-playground) log destinations (experiments, project
/// logs, datasets). Matches the TypeScript SDK's `GLOBAL_ID`.
pub(crate) const GLOBAL_LOG_ID: &str = "g";

/// The `log_id` used for playground log destinations.
pub(crate) const PLAYGROUND_LOG_ID: &str = "x";

/// The destination for a log row. Each variant represents a mutually exclusive
/// target: an experiment, project logs, dataset, or playground logs.
///
/// NOTE: The `untagged` attribute is only safe if the field sets are also
/// mutually exclusive. Variants are tried in order, so more specific ones
/// (with unique fields) must come before broader ones.
#[derive(Debug, Clone, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum LogDestination {
    /// Log to an experiment (for evaluation runs).
    Experiment { experiment_id: String },
    /// Log to a dataset.
    Dataset { dataset_id: String, log_id: String },
    /// Log to project logs (general observability).
    ProjectLogs { project_id: String, log_id: String },
    /// Log to playground logs (interactive sessions).
    PlaygroundLogs {
        prompt_session_id: String,
        log_id: String,
    },
}

impl LogDestination {
    /// Create a new experiment destination.
    pub fn experiment(experiment_id: impl Into<String>) -> Self {
        Self::Experiment {
            experiment_id: experiment_id.into(),
        }
    }

    /// Create a new dataset destination.
    #[allow(dead_code)]
    pub fn dataset(dataset_id: impl Into<String>) -> Self {
        Self::Dataset {
            dataset_id: dataset_id.into(),
            log_id: GLOBAL_LOG_ID.to_string(),
        }
    }

    /// Create a new project logs destination.
    pub fn project_logs(project_id: impl Into<String>) -> Self {
        Self::ProjectLogs {
            project_id: project_id.into(),
            log_id: GLOBAL_LOG_ID.to_string(),
        }
    }

    /// Create a new playground logs destination.
    pub fn playground_logs(prompt_session_id: impl Into<String>) -> Self {
        Self::PlaygroundLogs {
            prompt_session_id: prompt_session_id.into(),
            log_id: PLAYGROUND_LOG_ID.to_string(),
        }
    }

    /// Get the project_id if this is a ProjectLogs destination.
    pub fn project_id(&self) -> Option<&str> {
        match self {
            Self::ProjectLogs { project_id, .. } => Some(project_id),
            _ => None,
        }
    }

    /// Get the experiment_id if this is an Experiment destination.
    pub fn experiment_id(&self) -> Option<&str> {
        match self {
            Self::Experiment { experiment_id } => Some(experiment_id),
            _ => None,
        }
    }

    /// Get the dataset_id if this is a Dataset destination.
    pub fn dataset_id(&self) -> Option<&str> {
        match self {
            Self::Dataset { dataset_id, .. } => Some(dataset_id),
            _ => None,
        }
    }

    /// Get the log_id if present (Dataset, ProjectLogs, or PlaygroundLogs).
    pub fn log_id(&self) -> Option<&str> {
        match self {
            Self::Dataset { log_id, .. } => Some(log_id),
            Self::ProjectLogs { log_id, .. } => Some(log_id),
            Self::PlaygroundLogs { log_id, .. } => Some(log_id),
            Self::Experiment { .. } => None,
        }
    }

    /// Get the prompt_session_id if this is a PlaygroundLogs destination.
    #[allow(dead_code)]
    pub fn prompt_session_id(&self) -> Option<&str> {
        match self {
            Self::PlaygroundLogs {
                prompt_session_id, ..
            } => Some(prompt_session_id),
            _ => None,
        }
    }
}

pub(crate) use crate::api::transport::{Logs3OverflowInputRow, Logs3OverflowInputRowMeta};

/// The object ID keys that identify a row's destination, used for overflow metadata.
/// Matches the TypeScript SDK's OBJECT_ID_KEYS.
///
/// Note: `function_data` is included to match the TypeScript SDK's key set, but is not
/// yet a field on `Logs3Row`. It will be populated once a `FunctionLogs` destination
/// type is added in a future release.
#[allow(dead_code)]
pub(crate) const OBJECT_ID_KEYS: &[&str] = &[
    "experiment_id",
    "dataset_id",
    "prompt_session_id",
    "project_id",
    "log_id",
    "function_data",
];

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Logs3Row {
    pub id: String,
    #[serde(rename = "_is_merge", skip_serializing_if = "Option::is_none")]
    pub is_merge: Option<bool>,
    /// Paths that should stop deep-merging at this level (replacement instead of merge).
    /// Only used when `is_merge` is true.
    #[serde(rename = "_merge_paths", skip_serializing_if = "Option::is_none")]
    pub merge_paths: Option<Vec<Vec<String>>>,
    /// Absent on updates that must leave an existing row's trace identity unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_span_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span_parents: Option<Vec<String>>,
    #[serde(flatten)]
    pub destination: LogDestination,
    pub org_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scores: Option<HashMap<String, f64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics: Option<HashMap<String, f64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub span_attributes: Option<SpanAttributes>,
    #[serde(flatten, skip_serializing_if = "HashMap::is_empty")]
    pub extra: HashMap<String, Value>,
    /// Absent on identity-preserving updates, so they keep the row's creation time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created: Option<DateTime<Utc>>,
    /// Transaction ID assigned by the server for ordering purposes.
    /// Matches TS SDK's `_xact_id` / `TRANSACTION_ID_FIELD`. Clients may omit
    /// this; it is surfaced here for pass-through scenarios.
    #[serde(rename = "_xact_id", skip_serializing_if = "Option::is_none")]
    pub xact_id: Option<String>,
    /// When `true`, marks this row for deletion on the server.
    /// Matches TS SDK's `_object_delete` / `OBJECT_DELETE_FIELD`.
    #[serde(rename = "_object_delete", skip_serializing_if = "Option::is_none")]
    pub object_delete: Option<bool>,
    /// Source that produced this row. Matches TS SDK's `_audit_source`.
    /// Span rows use `"api"`; feedback rows use their [`FeedbackSource`](crate::FeedbackSource).
    #[serde(rename = "_audit_source", skip_serializing_if = "Option::is_none")]
    pub audit_source: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SpanPayload {
    pub row_id: String,
    /// `None` updates an existing row without sending trace identity, so the
    /// row keeps its span, root and parents.
    pub span_id: Option<String>,
    pub is_merge: bool,
    /// Set on feedback rows: their audit source, and they are never folded
    /// into other queued rows, so their provenance survives.
    #[serde(skip)]
    pub feedback: Option<crate::FeedbackSource>,
    pub span_components: Option<SpanComponents>,
    pub org_id: String,
    pub org_name: Option<String>,
    pub project_name: Option<String>,
    pub input: Option<Value>,
    pub output: Option<Value>,
    pub expected: Option<Value>,
    pub error: Option<Value>,
    pub scores: Option<HashMap<String, f64>>,
    pub metadata: Option<Map<String, Value>>,
    pub metrics: Option<HashMap<String, f64>>,
    pub tags: Option<Vec<String>>,
    pub context: Option<Value>,
    pub span_attributes: Option<SpanAttributes>,
    pub extra: HashMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ParentSpanInfo {
    Experiment {
        object_id: String,
    },
    ProjectLogs {
        object_id: String,
    },
    ProjectName {
        project_name: String,
    },
    PlaygroundLogs {
        object_id: String,
    },
    Dataset {
        object_id: String,
    },
    FullSpan {
        object_type: SpanObjectType,
        #[serde(skip_serializing_if = "Option::is_none")]
        object_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        compute_object_metadata_args: Option<Map<String, Value>>,
        span_id: String,
        root_span_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        span_parents: Option<Vec<String>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        propagated_event: Option<Map<String, Value>>,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PromptTokensDetails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    audio_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cached_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cache_creation_tokens: Option<u32>,
}

impl PromptTokensDetails {
    pub(crate) fn new(
        audio_tokens: Option<u32>,
        cached_tokens: Option<u32>,
        cache_creation_tokens: Option<u32>,
    ) -> Self {
        Self {
            audio_tokens,
            cached_tokens,
            cache_creation_tokens,
        }
    }

    pub fn audio_tokens(&self) -> Option<u32> {
        self.audio_tokens
    }

    pub fn cached_tokens(&self) -> Option<u32> {
        self.cached_tokens
    }

    pub fn cache_creation_tokens(&self) -> Option<u32> {
        self.cache_creation_tokens
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CompletionTokensDetails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    audio_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reasoning_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    accepted_prediction_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rejected_prediction_tokens: Option<u32>,
}

impl CompletionTokensDetails {
    pub(crate) fn new(
        audio_tokens: Option<u32>,
        reasoning_tokens: Option<u32>,
        accepted_prediction_tokens: Option<u32>,
        rejected_prediction_tokens: Option<u32>,
    ) -> Self {
        Self {
            audio_tokens,
            reasoning_tokens,
            accepted_prediction_tokens,
            rejected_prediction_tokens,
        }
    }

    pub fn audio_tokens(&self) -> Option<u32> {
        self.audio_tokens
    }

    pub fn reasoning_tokens(&self) -> Option<u32> {
        self.reasoning_tokens
    }

    pub fn accepted_prediction_tokens(&self) -> Option<u32> {
        self.accepted_prediction_tokens
    }

    pub fn rejected_prediction_tokens(&self) -> Option<u32> {
        self.rejected_prediction_tokens
    }
}

#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct UsageMetrics {
    pub(crate) prompt_tokens: Option<u32>,
    pub(crate) completion_tokens: Option<u32>,
    pub(crate) total_tokens: Option<u32>,
    pub(crate) reasoning_tokens: Option<u32>,
    pub(crate) prompt_cached_tokens: Option<u32>,
    pub(crate) prompt_cache_creation_tokens: Option<u32>,
    pub(crate) completion_reasoning_tokens: Option<u32>,
    pub(crate) prompt_tokens_details: Option<PromptTokensDetails>,
    pub(crate) completion_tokens_details: Option<CompletionTokensDetails>,
}

impl UsageMetrics {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn set_prompt_tokens(&mut self, value: u32) {
        self.prompt_tokens = Some(value);
    }

    pub(crate) fn set_completion_tokens(&mut self, value: u32) {
        self.completion_tokens = Some(value);
    }

    pub(crate) fn set_total_tokens(&mut self, value: u32) {
        self.total_tokens = Some(value);
    }

    pub(crate) fn set_reasoning_tokens(&mut self, value: u32) {
        self.reasoning_tokens = Some(value);
    }

    pub(crate) fn set_prompt_cached_tokens(&mut self, value: u32) {
        self.prompt_cached_tokens = Some(value);
    }

    pub(crate) fn set_prompt_cache_creation_tokens(&mut self, value: u32) {
        self.prompt_cache_creation_tokens = Some(value);
    }

    pub(crate) fn set_completion_reasoning_tokens(&mut self, value: u32) {
        self.completion_reasoning_tokens = Some(value);
    }

    pub(crate) fn set_prompt_tokens_details(&mut self, value: PromptTokensDetails) {
        self.prompt_tokens_details = Some(value);
    }

    pub(crate) fn set_completion_tokens_details(&mut self, value: CompletionTokensDetails) {
        self.completion_tokens_details = Some(value);
    }

    pub fn prompt_tokens(&self) -> Option<u32> {
        self.prompt_tokens
    }

    pub fn completion_tokens(&self) -> Option<u32> {
        self.completion_tokens
    }

    pub fn total_tokens(&self) -> Option<u32> {
        self.total_tokens
    }

    pub fn reasoning_tokens(&self) -> Option<u32> {
        self.reasoning_tokens
    }

    pub fn prompt_cached_tokens(&self) -> Option<u32> {
        self.prompt_cached_tokens
    }

    pub fn prompt_cache_creation_tokens(&self) -> Option<u32> {
        self.prompt_cache_creation_tokens
    }

    pub fn completion_reasoning_tokens(&self) -> Option<u32> {
        self.completion_reasoning_tokens
    }

    pub fn prompt_tokens_details(&self) -> Option<&PromptTokensDetails> {
        self.prompt_tokens_details.as_ref()
    }

    pub fn completion_tokens_details(&self) -> Option<&CompletionTokensDetails> {
        self.completion_tokens_details.as_ref()
    }
}

/// Usage statistics that can deserialize from both OpenAI and Anthropic formats.
///
/// OpenAI uses `prompt_tokens`/`completion_tokens`, while Anthropic uses
/// `input_tokens`/`output_tokens`. The serde aliases allow this struct to
/// deserialize from either format automatically.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[non_exhaustive]
pub struct Usage {
    #[serde(default, alias = "input_tokens")]
    prompt_tokens: u32,
    #[serde(default, alias = "output_tokens")]
    completion_tokens: u32,
    #[serde(default)]
    total_tokens: u32,
    #[serde(default)]
    reasoning_tokens: Option<u32>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "cache_read_input_tokens"
    )]
    prompt_cached_tokens: Option<u32>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        alias = "cache_creation_input_tokens"
    )]
    prompt_cache_creation_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    completion_reasoning_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt_tokens_details: Option<PromptTokensDetails>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    completion_tokens_details: Option<CompletionTokensDetails>,
}

impl Usage {
    /// Create a Usage from UsageMetrics, returning None if no metrics are present.
    pub fn from_metrics(metrics: UsageMetrics) -> Option<Self> {
        let has_metrics = metrics.prompt_tokens().is_some()
            || metrics.completion_tokens().is_some()
            || metrics.total_tokens().is_some()
            || metrics.reasoning_tokens().is_some()
            || metrics.prompt_cached_tokens().is_some()
            || metrics.prompt_cache_creation_tokens().is_some()
            || metrics.completion_reasoning_tokens().is_some();

        if !has_metrics {
            return None;
        }

        let prompt = metrics.prompt_tokens().unwrap_or_default();
        let completion = metrics.completion_tokens().unwrap_or_default();
        let total = metrics
            .total_tokens()
            .or_else(|| {
                if prompt != 0 || completion != 0 {
                    Some(prompt + completion)
                } else {
                    None
                }
            })
            .unwrap_or_default();
        let prompt_details = metrics.prompt_tokens_details().cloned();
        let completion_details = metrics.completion_tokens_details().cloned();

        Some(Self {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: total,
            reasoning_tokens: metrics.reasoning_tokens(),
            prompt_cached_tokens: metrics.prompt_cached_tokens().or_else(|| {
                prompt_details
                    .as_ref()
                    .and_then(|details| details.cached_tokens())
            }),
            prompt_cache_creation_tokens: metrics.prompt_cache_creation_tokens().or_else(|| {
                prompt_details
                    .as_ref()
                    .and_then(|details| details.cache_creation_tokens())
            }),
            completion_reasoning_tokens: metrics.completion_reasoning_tokens().or_else(|| {
                completion_details
                    .as_ref()
                    .and_then(|details| details.reasoning_tokens())
            }),
            prompt_tokens_details: prompt_details,
            completion_tokens_details: completion_details,
        })
    }

    pub fn prompt_tokens(&self) -> u32 {
        self.prompt_tokens
    }

    pub fn completion_tokens(&self) -> u32 {
        self.completion_tokens
    }

    pub fn total_tokens(&self) -> u32 {
        self.total_tokens
    }

    pub fn reasoning_tokens(&self) -> Option<u32> {
        self.reasoning_tokens
    }

    pub fn prompt_cached_tokens(&self) -> Option<u32> {
        self.prompt_cached_tokens
    }

    pub fn prompt_cache_creation_tokens(&self) -> Option<u32> {
        self.prompt_cache_creation_tokens
    }

    pub fn completion_reasoning_tokens(&self) -> Option<u32> {
        self.completion_reasoning_tokens
    }

    pub fn prompt_tokens_details(&self) -> Option<&PromptTokensDetails> {
        self.prompt_tokens_details.as_ref()
    }

    pub fn completion_tokens_details(&self) -> Option<&CompletionTokensDetails> {
        self.completion_tokens_details.as_ref()
    }
}

pub fn usage_metrics_to_map(usage: UsageMetrics) -> HashMap<String, f64> {
    let mut metrics = HashMap::new();
    insert_metric(&mut metrics, "prompt_tokens", usage.prompt_tokens());
    insert_metric(&mut metrics, "completion_tokens", usage.completion_tokens());
    insert_metric(&mut metrics, "tokens", usage.total_tokens());
    insert_metric(&mut metrics, "reasoning_tokens", usage.reasoning_tokens());
    insert_metric(
        &mut metrics,
        "completion_reasoning_tokens",
        usage.completion_reasoning_tokens(),
    );
    insert_metric(
        &mut metrics,
        "prompt_cached_tokens",
        usage.prompt_cached_tokens(),
    );
    insert_metric(
        &mut metrics,
        "prompt_cache_creation_tokens",
        usage.prompt_cache_creation_tokens(),
    );

    if let Some(details) = usage.prompt_tokens_details() {
        insert_metric(&mut metrics, "prompt_audio_tokens", details.audio_tokens());
        if usage.prompt_cached_tokens().is_none() {
            insert_metric(
                &mut metrics,
                "prompt_cached_tokens",
                details.cached_tokens(),
            );
        }
        if usage.prompt_cache_creation_tokens().is_none() {
            insert_metric(
                &mut metrics,
                "prompt_cache_creation_tokens",
                details.cache_creation_tokens(),
            );
        }
    }

    if let Some(details) = usage.completion_tokens_details() {
        insert_metric(
            &mut metrics,
            "completion_audio_tokens",
            details.audio_tokens(),
        );
        if usage.completion_reasoning_tokens().is_none() {
            insert_metric(
                &mut metrics,
                "completion_reasoning_tokens",
                details.reasoning_tokens(),
            );
        }
        insert_metric(
            &mut metrics,
            "completion_accepted_prediction_tokens",
            details.accepted_prediction_tokens(),
        );
        insert_metric(
            &mut metrics,
            "completion_rejected_prediction_tokens",
            details.rejected_prediction_tokens(),
        );
    }

    metrics
}

fn insert_metric(metrics: &mut HashMap<String, f64>, key: &str, value: Option<u32>) {
    if let Some(value) = value {
        metrics.insert(key.to_string(), value as f64);
    }
}

#[derive(Debug, Clone)]
pub(crate) struct DatasetRecordOrigin {
    pub object_id: String,
    pub id: String,
    pub xact_id: String,
    pub created: Option<String>,
}
impl DatasetRecordOrigin {
    pub fn into_value(self) -> Value {
        let mut value = serde_json::json!({
            "object_type": "dataset", "object_id": self.object_id,
            "id": self.id, "_xact_id": self.xact_id,
        });
        if let Some(created) = self.created {
            value["created"] = Value::String(created);
        }
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn log_destination_experiment_serializes_flat() {
        let dest = LogDestination::experiment("exp-123");
        let json = serde_json::to_value(&dest).unwrap();

        assert_eq!(json, json!({"experiment_id": "exp-123"}));
        // No log_id field for experiments
        assert!(json.get("log_id").is_none());
    }

    #[test]
    fn log_destination_project_logs_serializes_with_log_id() {
        let dest = LogDestination::project_logs("proj-456");
        let json = serde_json::to_value(&dest).unwrap();

        assert_eq!(json.get("project_id").unwrap(), "proj-456");
        assert_eq!(json.get("log_id").unwrap(), "g");
    }

    #[test]
    fn log_destination_playground_serializes_with_log_id() {
        let dest = LogDestination::playground_logs("session-789");
        let json = serde_json::to_value(&dest).unwrap();

        assert_eq!(json.get("prompt_session_id").unwrap(), "session-789");
        assert_eq!(json.get("log_id").unwrap(), "x");
    }

    #[test]
    fn log_destination_deserializes_experiment() {
        let json = json!({"experiment_id": "exp-123"});
        let dest: LogDestination = serde_json::from_value(json).unwrap();

        assert!(
            matches!(dest, LogDestination::Experiment { experiment_id } if experiment_id == "exp-123")
        );
    }

    #[test]
    fn log_destination_deserializes_project_logs() {
        let json = json!({"project_id": "proj-456", "log_id": "g"});
        let dest: LogDestination = serde_json::from_value(json).unwrap();

        assert!(
            matches!(dest, LogDestination::ProjectLogs { project_id, log_id }
            if project_id == "proj-456" && log_id == "g")
        );
    }

    #[test]
    fn log_destination_deserializes_playground() {
        let json = json!({"prompt_session_id": "session-789", "log_id": "x"});
        let dest: LogDestination = serde_json::from_value(json).unwrap();

        assert!(
            matches!(dest, LogDestination::PlaygroundLogs { prompt_session_id, log_id }
            if prompt_session_id == "session-789" && log_id == "x")
        );
    }

    #[test]
    fn log_destination_rejects_empty_object() {
        let json = json!({});
        let result: Result<LogDestination, _> = serde_json::from_value(json);

        assert!(result.is_err());
    }

    #[test]
    fn log_destination_rejects_missing_required_fields() {
        // project_id without log_id should fail to match ProjectLogs,
        // and won't match other variants either
        let json = json!({"project_id": "proj-456"});
        let result: Result<LogDestination, _> = serde_json::from_value(json);

        assert!(result.is_err());
    }

    #[test]
    fn logs3_row_flattens_destination() {
        let row = Logs3Row {
            id: "row-1".to_string(),
            is_merge: None,
            merge_paths: None,
            span_id: Some("span-1".to_string()),
            root_span_id: Some("span-1".to_string()),
            span_parents: None,
            destination: LogDestination::experiment("exp-123"),
            org_id: "org-1".to_string(),
            org_name: None,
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
            extra: HashMap::new(),
            created: Some(Utc::now()),
            xact_id: None,
            object_delete: None,
            audit_source: None,
        };

        let json = serde_json::to_value(&row).unwrap();

        // experiment_id should be at top level, not nested
        assert_eq!(json.get("experiment_id").unwrap(), "exp-123");
        assert!(json.get("destination").is_none());
        // No log_id for experiments
        assert!(json.get("log_id").is_none());
        // org_id and created are always present
        assert!(json.get("org_id").is_some());
        assert!(json.get("created").is_some());
    }

    #[test]
    fn parent_span_info_full_span_serializes_object_type_as_u8() {
        let parent = ParentSpanInfo::FullSpan {
            object_type: SpanObjectType::Experiment,
            object_id: Some("exp-123".to_string()),
            span_id: "span-1".to_string(),
            root_span_id: "root-1".to_string(),
            compute_object_metadata_args: None,
            span_parents: Some(vec!["parent-1".to_string()]),
            propagated_event: None,
        };

        let json = serde_json::to_value(&parent).unwrap();
        let obj = json.get("FullSpan").unwrap();

        // SpanObjectType serializes as u8 for wire compatibility
        assert_eq!(obj.get("object_type").unwrap(), 1);
        assert_eq!(obj.get("span_parents").unwrap(), &json!(["parent-1"]));
    }

    #[test]
    fn parent_span_info_deserializes_with_typed_object_type() {
        // Deserializes from integer (wire format) into SpanObjectType
        let json = json!({
            "FullSpan": {
                "object_type": 1,
                "object_id": "exp-123",
                "span_id": "span-1",
                "root_span_id": "root-1",
                "span_parents": ["parent-1"]
            }
        });

        let parent: ParentSpanInfo = serde_json::from_value(json).unwrap();

        match parent {
            ParentSpanInfo::FullSpan {
                object_type,
                span_parents,
                ..
            } => {
                assert_eq!(object_type, SpanObjectType::Experiment);
                assert_eq!(span_parents, Some(vec!["parent-1".to_string()]));
            }
            _ => panic!("Expected FullSpan variant"),
        }
    }

    #[test]
    fn parent_span_info_serializes_propagated_event() {
        let parent = ParentSpanInfo::FullSpan {
            object_type: SpanObjectType::ProjectLogs,
            object_id: Some("proj-123".to_string()),
            span_id: "span-1".to_string(),
            root_span_id: "root-1".to_string(),
            compute_object_metadata_args: None,
            span_parents: Some(vec!["parent-1".to_string()]),
            propagated_event: Some(Map::from_iter([(
                "metrics".to_string(),
                json!({ "foo": 0.1 }),
            )])),
        };

        let json = serde_json::to_value(&parent).unwrap();
        let obj = json.get("FullSpan").unwrap();
        assert_eq!(
            obj.get("propagated_event").unwrap(),
            &json!({ "metrics": { "foo": 0.1 } })
        );
        assert_eq!(obj.get("span_parents").unwrap(), &json!(["parent-1"]));
    }

    #[test]
    fn parent_span_info_rejects_invalid_object_type() {
        // Invalid integer value should fail
        let json = json!({
            "FullSpan": {
                "object_type": 99,
                "object_id": "exp-123",
                "span_id": "span-1",
                "root_span_id": "root-1"
            }
        });

        let result: Result<ParentSpanInfo, _> = serde_json::from_value(json);
        assert!(result.is_err());
    }

    #[test]
    fn parent_span_info_rejects_string_object_type() {
        // String value should fail (must be integer)
        let json = json!({
            "FullSpan": {
                "object_type": "Experiment",
                "object_id": "exp-123",
                "span_id": "span-1",
                "root_span_id": "root-1"
            }
        });

        let result: Result<ParentSpanInfo, _> = serde_json::from_value(json);
        assert!(result.is_err());
    }

    #[test]
    fn span_object_type_try_from_u8() {
        assert_eq!(SpanObjectType::try_from(1), Ok(SpanObjectType::Experiment));
        assert_eq!(SpanObjectType::try_from(2), Ok(SpanObjectType::ProjectLogs));
        assert_eq!(
            SpanObjectType::try_from(3),
            Ok(SpanObjectType::PlaygroundLogs)
        );
        assert_eq!(SpanObjectType::try_from(0), Err(InvalidSpanObjectType(0)));
        assert_eq!(SpanObjectType::try_from(99), Err(InvalidSpanObjectType(99)));
    }

    #[test]
    fn span_type_serializes_as_snake_case() {
        assert_eq!(serde_json::to_value(SpanType::Llm).unwrap(), json!("llm"));
        assert_eq!(
            serde_json::to_value(SpanType::Score).unwrap(),
            json!("score")
        );
        assert_eq!(
            serde_json::to_value(SpanType::Function).unwrap(),
            json!("function")
        );
        assert_eq!(
            serde_json::to_value(SpanType::Automation).unwrap(),
            json!("automation")
        );
        assert_eq!(
            serde_json::to_value(SpanType::Facet).unwrap(),
            json!("facet")
        );
        assert_eq!(
            serde_json::to_value(SpanType::Preprocessor).unwrap(),
            json!("preprocessor")
        );
    }

    #[test]
    fn span_type_deserializes_from_snake_case() {
        let llm: SpanType = serde_json::from_value(json!("llm")).unwrap();
        assert_eq!(llm, SpanType::Llm);

        let tool: SpanType = serde_json::from_value(json!("tool")).unwrap();
        assert_eq!(tool, SpanType::Tool);

        let automation: SpanType = serde_json::from_value(json!("automation")).unwrap();
        assert_eq!(automation, SpanType::Automation);

        let facet: SpanType = serde_json::from_value(json!("facet")).unwrap();
        assert_eq!(facet, SpanType::Facet);

        let preprocessor: SpanType = serde_json::from_value(json!("preprocessor")).unwrap();
        assert_eq!(preprocessor, SpanType::Preprocessor);
    }

    #[test]
    fn span_attributes_serializes_flat_with_extras() {
        let attrs = SpanAttributes {
            name: Some("my-span".to_string()),
            span_type: Some(SpanType::Llm),
            purpose: None,
            extra: [("custom_field".to_string(), json!(42))]
                .into_iter()
                .collect(),
        };

        let json = serde_json::to_value(&attrs).unwrap();

        // All fields should be at top level (flat, not nested "extra")
        assert_eq!(json.get("name").unwrap(), "my-span");
        assert_eq!(json.get("type").unwrap(), "llm");
        assert_eq!(json.get("custom_field").unwrap(), 42);
        // No "extra" key in output
        assert!(json.get("extra").is_none());
        // purpose is None so should be omitted
        assert!(json.get("purpose").is_none());
    }

    #[test]
    fn span_attributes_deserializes_with_passthrough() {
        let json = json!({
            "name": "test-span",
            "type": "score",
            "purpose": "scorer",
            "exec_counter": 5,
            "unknown_field": "hello"
        });

        let attrs: SpanAttributes = serde_json::from_value(json).unwrap();

        assert_eq!(attrs.name, Some("test-span".to_string()));
        assert_eq!(attrs.span_type, Some(SpanType::Score));
        assert_eq!(attrs.purpose, Some("scorer".to_string()));
        // Unknown fields captured in extra
        assert_eq!(attrs.extra.get("exec_counter").unwrap(), &json!(5));
        assert_eq!(attrs.extra.get("unknown_field").unwrap(), &json!("hello"));
    }

    #[test]
    fn span_attributes_empty_serializes_to_empty_object() {
        let attrs = SpanAttributes::default();
        let json = serde_json::to_value(&attrs).unwrap();

        assert_eq!(json, json!({}));
    }
}
