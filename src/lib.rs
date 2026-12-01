mod completion;
mod dataset;
mod delivery;
mod error;
pub mod eval;
mod experiments;
mod extractors;
mod http;
mod internal;
mod json_merge;
mod log_queue;
mod logger;
mod logs3;
mod operation;
mod project;
mod resolution;
mod runtime;
mod scheduler;
mod service;
mod span;
mod span_components;
mod stream;
#[cfg(test)]
pub(crate) mod test_utils;
mod types;

/// Generated client for the public Braintrust REST API.
pub use braintrust_api_client as api;

pub use completion::{BlockingWaitError, Completion};
pub use dataset::{
    dataset_fields_builder, dataset_insert_builder, DatasetBuilderError, DatasetFields,
    DatasetFieldsBuilder, DatasetInsert, DatasetInsertBuilder, DatasetRecord, DatasetSummary,
};
pub use delivery::{
    DeliveryError, DeliveryReceipt, EnqueueError, ExecutionError, FlushError, FlushFailure,
    FlushReport, ShutdownError, ShutdownReport, WriteError,
};
pub use error::{BraintrustError, Result};
pub use experiments::{
    feedback_builder, repo_info_builder, BaseExperimentInfo, ExperimentBuilderError,
    ExperimentSummary, ExportedExperiment, Feedback, FeedbackBuilder, GitMetadataCollect,
    GitMetadataField, GitMetadataSettings, MetricSummary, ProjectMetadata, RepoInfo,
    RepoInfoBuilder, ScoreSummary,
};
pub use extractors::{extract_anthropic_usage, extract_openai_usage};
pub use log_queue::{DroppedRows, LogQueueConfig, TokenProvider};
pub use logger::{
    BraintrustClient, BraintrustClientBuilder, LoginState, OrgInfo, DEFAULT_API_URL,
    DEFAULT_APP_URL,
};
pub use logs3::{Logs3BatchUploader, Logs3UploadResult};
pub use span::{
    span_log_builder, span_origin_builder, SpanLog, SpanLogBuilder, SpanOrigin, SpanOriginBuilder,
    SpanOriginEnvironment,
};
pub use span_components::{project_logs_identifier, ProjectLogsIdentifier, SpanComponents};
pub use stream::{
    wrap_stream_with_span, BraintrustStream, ChatMessage, ChatMessageBuilder,
    ChatMessageBuilderError, FinalizedStream, FinalizedStreamBuilder, FinalizedStreamBuilderError,
    FunctionCall, FunctionCallBuilder, FunctionCallBuilderError, OutputChoice, OutputChoiceBuilder,
    OutputChoiceBuilderError, StreamMetadata, StreamMetadataBuilder, StreamMetadataBuilderError,
    ToolCall, ToolCallBuilder, ToolCallBuilderError,
};
pub use types::{
    CompletionTokensDetails, InvalidSpanObjectType, ParentSpanInfo, PromptTokensDetails,
    SpanObjectType, SpanType, Usage, UsageMetrics,
};

pub use runtime::ServiceRuntime;
pub use service::{configure_service, ServiceConfig};

pub use project::Project;

/// A span using the shared SDK service.
pub type SpanHandle = span::SpanHandle<BraintrustClient>;
/// Builder for a span using the shared SDK service.
pub type SpanBuilder = span::SpanBuilder<BraintrustClient>;
/// A dataset using the shared SDK service.
pub type Dataset = dataset::Dataset<BraintrustClient>;
/// Builder for a dataset using the shared SDK service.
pub type DatasetBuilder = dataset::DatasetBuilder<BraintrustClient>;
/// Ordered, paginated records from a dataset.
pub type DatasetIterator = dataset::DatasetIterator<BraintrustClient>;
/// An experiment using the shared SDK service.
pub type Experiment = experiments::Experiment<BraintrustClient>;
/// Builder for an experiment using the shared SDK service.
pub type ExperimentBuilder = experiments::ExperimentBuilder<BraintrustClient>;
