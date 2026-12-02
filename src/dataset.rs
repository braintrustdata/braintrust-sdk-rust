//! Dataset support for managing test/evaluation data.
//!
//! Datasets allow you to:
//! - Create and manage versioned collections of test records
//! - Insert, update, and delete records
//! - Fetch records with pagination
//!
//! # Example
//!
//! ```no_run
//! use braintrust_sdk_rust::{BraintrustClient, DatasetInsert};
//! use serde_json::json;
//! # async fn example(client: &BraintrustClient) -> anyhow::Result<()> {
//! let dataset = client
//!     .dataset_builder()
//!     .await?
//!     .project_name("my-project")
//!     .dataset_name("test-cases")
//!     .build()?;
//!
//! let id = dataset.insert(
//!     DatasetInsert::builder()
//!         .input(json!({"question": "What is 2+2?"}))
//!         .expected(json!({"answer": "4"}))
//!         .build()
//! ).await?;
//!
//! dataset.flush().await?;
//! # Ok(())
//! # }
//! ```

use futures::FutureExt;
use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::{Mutex, OnceCell};
use uuid::Uuid;

use crate::error::Result;
use crate::log_queue::Credential;
use crate::span::SpanSubmitter;
use crate::types::{ParentSpanInfo, SpanPayload};

// ============================================================================
// Dataset Insert Types
// ============================================================================

/// Fields stored in a dataset record. Absent fields are omitted from the wire.
///
/// ```
/// use braintrust_sdk_rust::DatasetFields;
/// use serde_json::json;
/// let fields = DatasetFields::builder().input(json!(null)).tags(vec!["test".into()]).build();
/// assert_eq!(fields.input(), Some(&json!(null)));
/// assert!(fields.expected().is_none());
/// ```
///
/// Construct fields through the builder rather than depending on their layout:
///
/// ```compile_fail
/// use braintrust_sdk_rust::DatasetFields;
/// let mut fields = DatasetFields::default();
/// fields.input = Some(serde_json::json!(1));
/// ```
#[derive(bon::Builder, Debug, Clone, Default, Serialize)]
pub struct DatasetFields {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(into)]
    pub(crate) input: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[builder(into)]
    pub(crate) expected: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) metadata: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tags: Option<Vec<String>>,
}
impl DatasetFields {
    /// Return the supplied input, including an explicit JSON null.
    pub fn input(&self) -> Option<&Value> {
        self.input.as_ref()
    }
    /// Return the expected output, if supplied.
    pub fn expected(&self) -> Option<&Value> {
        self.expected.as_ref()
    }
    /// Return the metadata entries, if supplied.
    pub fn metadata(&self) -> Option<&Map<String, Value>> {
        self.metadata.as_ref()
    }
    /// Return the tags, if supplied.
    pub fn tags(&self) -> Option<&[String]> {
        self.tags.as_deref()
    }
}

/// Data to insert into a dataset. Input is required, including when its value is JSON null.
///
/// ```
/// use braintrust_sdk_rust::DatasetInsert;
/// use serde_json::json;
/// let record = DatasetInsert::builder().input(json!(null)).build();
/// assert_eq!(record.input(), &json!(null));
/// ```
///
/// Missing input is rejected at compile time:
///
/// ```compile_fail
/// use braintrust_sdk_rust::DatasetInsert;
/// let record = DatasetInsert::builder().expected(serde_json::json!(4)).build();
/// ```
///
/// There is no default record that bypasses the required input:
///
/// ```compile_fail
/// use braintrust_sdk_rust::DatasetInsert;
/// let record = DatasetInsert::default();
/// ```
#[derive(bon::Builder, Debug, Clone)]
pub struct DatasetInsert {
    #[builder(field)]
    pub(crate) metadata: Option<Map<String, Value>>,
    #[builder(field)]
    pub(crate) tags: Option<Vec<String>>,
    #[builder(into)]
    pub(crate) input: Value,
    #[builder(into)]
    pub(crate) expected: Option<Value>,
}

impl DatasetInsert {
    /// Return the input, including an explicit JSON null.
    pub fn input(&self) -> &Value {
        &self.input
    }
    /// Return the expected output, if supplied.
    pub fn expected(&self) -> Option<&Value> {
        self.expected.as_ref()
    }
    /// Return the metadata entries, if supplied.
    pub fn metadata(&self) -> Option<&Map<String, Value>> {
        self.metadata.as_ref()
    }
    /// Return the tags, if supplied.
    pub fn tags(&self) -> Option<&[String]> {
        self.tags.as_deref()
    }
}

impl From<DatasetInsert> for DatasetFields {
    fn from(record: DatasetInsert) -> Self {
        Self {
            input: Some(record.input),
            expected: record.expected,
            metadata: record.metadata,
            tags: record.tags,
        }
    }
}

impl<S: dataset_insert_builder::State> DatasetInsertBuilder<S> {
    pub fn metadata(mut self, value: Map<String, Value>) -> Self {
        self.metadata = Some(value);
        self
    }
    pub fn metadata_entry(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.metadata
            .get_or_insert_with(Map::new)
            .insert(key.into(), value.into());
        self
    }
    pub fn tags(mut self, value: Vec<String>) -> Self {
        self.tags = Some(value);
        self
    }
    pub fn tag(mut self, value: impl Into<String>) -> Self {
        self.tags.get_or_insert_with(Vec::new).push(value.into());
        self
    }
}
// ============================================================================
// Dataset Record
// ============================================================================

/// A record within a dataset.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DatasetRecord {
    /// Unique record ID.
    pub(crate) id: String,
    /// Input data for the operation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) input: Option<Value>,
    /// Expected output for evaluation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) expected: Option<Value>,
    /// Key-value metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) metadata: Option<Map<String, Value>>,
    /// String tags for filtering.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tags: Option<Vec<String>>,
    /// Transaction ID (for versioning).
    #[serde(rename = "_xact_id", skip_serializing_if = "Option::is_none")]
    pub(crate) xact_id: Option<String>,
    /// ISO 8601 timestamp.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) created: Option<String>,
}

// ============================================================================
// Dataset Summary
// ============================================================================

/// Summary statistics about a dataset.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DatasetSummary {
    project_name: String,
    dataset_name: String,
    project_id: Option<String>,
    dataset_id: Option<String>,
    project_url: Option<String>,
    dataset_url: Option<String>,
    total_records: Option<u64>,
}

impl DatasetSummary {
    /// Create a new DatasetSummary (internal use).
    #[allow(dead_code)]
    pub(crate) fn new(project_name: String, dataset_name: String) -> Self {
        Self {
            project_name,
            dataset_name,
            project_id: None,
            dataset_id: None,
            project_url: None,
            dataset_url: None,
            total_records: None,
        }
    }

    /// Get the project name.
    pub fn project_name(&self) -> &str {
        &self.project_name
    }

    /// Get the dataset name.
    pub fn dataset_name(&self) -> &str {
        &self.dataset_name
    }

    /// Get the project ID (if known).
    pub fn project_id(&self) -> Option<&str> {
        self.project_id.as_deref()
    }

    /// Get the dataset ID (if known).
    pub fn dataset_id(&self) -> Option<&str> {
        self.dataset_id.as_deref()
    }

    /// Get the project URL (if available).
    pub fn project_url(&self) -> Option<&str> {
        self.project_url.as_deref()
    }

    /// Get the dataset URL (if available).
    pub fn dataset_url(&self) -> Option<&str> {
        self.dataset_url.as_deref()
    }

    /// Get the total number of records.
    pub fn total_records(&self) -> Option<u64> {
        self.total_records
    }
}

// ============================================================================
// Dataset Registration Types (Internal)
// ============================================================================

/// Metadata about a dataset, cached after registration.
#[derive(Debug, Clone)]
pub(crate) struct DatasetMetadata {
    pub dataset_id: String,
    #[allow(dead_code)]
    pub project_id: String,
}

pub(crate) use crate::api::{DatasetRegisterRequest, DatasetRegisterResponse};

// ============================================================================
// BTQL Query Types (Internal)
// ============================================================================

/// BTQL query for fetching dataset records.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct BTQLQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub query: BTQLQueryInner,
}

/// Inner BTQL query structure.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct BTQLQueryInner {
    /// Dataset reference: dataset('id')
    pub from: String,
    /// Maximum records per page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    /// Pagination cursor token.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// Response from BTQL query.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct BTQLResponse {
    /// Records in JSONL format.
    #[serde(default)]
    pub data: Vec<DatasetRecord>,
    /// Cursor for next page (None if last page).
    pub cursor: Option<String>,
}

// ============================================================================
// Dataset Summary API Types (Internal)
// ============================================================================

pub(crate) use crate::api::DatasetSummaryResponse;

// ============================================================================
// Traits for API Operations
// ============================================================================

/// Trait for registering datasets.
#[async_trait]
pub(crate) trait DatasetRegistrar: Send + Sync {
    /// Register a dataset with the API.
    async fn register_dataset(
        &self,
        token: &str,
        request: DatasetRegisterRequest,
    ) -> Result<DatasetRegisterResponse>;
}

/// Trait for fetching dataset records via BTQL.
#[async_trait]
pub(crate) trait DatasetFetcher: Send + Sync {
    /// Fetch dataset records via BTQL query.
    async fn fetch_dataset_records(&self, token: &str, query: BTQLQuery) -> Result<BTQLResponse>;
}

/// Trait for fetching dataset summary.
#[async_trait]
pub(crate) trait DatasetSummarizer: Send + Sync {
    /// Fetch dataset summary.
    async fn fetch_dataset_summary(
        &self,
        token: &str,
        dataset_id: &str,
    ) -> Result<DatasetSummaryResponse>;
}

// ============================================================================
// DatasetBuilder Error Types
// ============================================================================

/// Error type for DatasetBuilder validation.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum DatasetBuilderError {
    /// Project name is required but was not provided.
    MissingProjectName,
    /// Dataset name is required but was not provided.
    MissingDatasetName,
}

impl fmt::Display for DatasetBuilderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingProjectName => {
                write!(f, "project_name is required but was not provided")
            }
            Self::MissingDatasetName => {
                write!(f, "dataset_name is required but was not provided")
            }
        }
    }
}

impl std::error::Error for DatasetBuilderError {}

// ============================================================================
// DatasetBuilder
// ============================================================================

/// Builder for creating datasets with lazy registration.
#[allow(private_bounds)]
pub struct DatasetBuilder<S: SpanSubmitter + DatasetRegistrar + DatasetFetcher + DatasetSummarizer>
{
    submitter: Arc<S>,
    token: String,
    org_name: String,
    org_id: String,
    project_name: Option<String>,
    dataset_name: Option<String>,
    description: Option<String>,
    metadata: Option<Map<String, Value>>,
}

impl<S: SpanSubmitter + DatasetRegistrar + DatasetFetcher + DatasetSummarizer> Clone
    for DatasetBuilder<S>
{
    fn clone(&self) -> Self {
        Self {
            submitter: Arc::clone(&self.submitter),
            token: self.token.clone(),
            org_name: self.org_name.clone(),
            org_id: self.org_id.clone(),
            project_name: self.project_name.clone(),
            dataset_name: self.dataset_name.clone(),
            description: self.description.clone(),
            metadata: self.metadata.clone(),
        }
    }
}

#[allow(private_bounds)]
impl<S: SpanSubmitter + DatasetRegistrar + DatasetFetcher + DatasetSummarizer + 'static>
    DatasetBuilder<S>
{
    /// Create a new DatasetBuilder (internal use).
    pub(crate) fn new(
        submitter: Arc<S>,
        token: impl Into<String>,
        org_name: impl Into<String>,
    ) -> Self {
        Self {
            submitter,
            token: token.into(),
            org_name: org_name.into(),
            org_id: String::new(),
            project_name: None,
            dataset_name: None,
            description: None,
            metadata: None,
        }
    }

    pub(crate) fn org_id(mut self, org_id: String) -> Self {
        self.org_id = org_id;
        self
    }

    /// Set the project name (required).
    pub fn project_name(mut self, project_name: impl Into<String>) -> Self {
        self.project_name = Some(project_name.into());
        self
    }

    /// Set the dataset name (required).
    pub fn dataset_name(mut self, dataset_name: impl Into<String>) -> Self {
        self.dataset_name = Some(dataset_name.into());
        self
    }

    /// Set the dataset description.
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Set the dataset metadata.
    pub fn metadata(mut self, metadata: Map<String, Value>) -> Self {
        self.metadata = Some(metadata);
        self
    }

    /// Add a single metadata entry.
    pub fn metadata_entry(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.metadata
            .get_or_insert_with(Map::new)
            .insert(key.into(), value.into());
        self
    }

    /// Build the dataset (lazy registration).
    pub fn build(self) -> std::result::Result<Dataset<S>, DatasetBuilderError> {
        let project_name = self
            .project_name
            .ok_or(DatasetBuilderError::MissingProjectName)?;
        let dataset_name = self
            .dataset_name
            .ok_or(DatasetBuilderError::MissingDatasetName)?;

        Ok(Dataset {
            submitter: self.submitter.for_resource(&self.org_id),
            token: self.token,
            org_name: self.org_name,
            org_id: self.org_id,
            project_name,
            dataset_name,
            description: self.description,
            metadata: self.metadata,
            lazy_metadata: Arc::new(OnceCell::new()),
            pending_rows: Default::default(),
            active_flush: Default::default(),
        })
    }
}

// ============================================================================
// Dataset
// ============================================================================

// Only delivered queue outcomes are shared. Each registration keeps its
// own error, including any original reqwest transport cause.
type DatasetFlush = futures::future::Shared<
    futures::future::BoxFuture<'static, Option<std::result::Result<(), crate::FlushError>>>,
>;

/// A dataset for storing test/evaluation data.
///
/// Datasets are lazily registered with the API on first use.
#[allow(private_bounds)]
pub struct Dataset<S: SpanSubmitter + DatasetRegistrar + DatasetFetcher + DatasetSummarizer> {
    submitter: Arc<S>,
    token: String,
    org_name: String,
    org_id: String,
    project_name: String,
    dataset_name: String,
    description: Option<String>,
    metadata: Option<Map<String, Value>>,
    lazy_metadata: Arc<OnceCell<DatasetMetadata>>,
    pending_rows: Arc<std::sync::Mutex<PendingDatasetRows>>,
    active_flush: Arc<std::sync::Mutex<Option<DatasetFlush>>>,
}

impl<S: SpanSubmitter + DatasetRegistrar + DatasetFetcher + DatasetSummarizer> Clone
    for Dataset<S>
{
    fn clone(&self) -> Self {
        Self {
            submitter: self.submitter.clone(),
            token: self.token.clone(),
            org_name: self.org_name.clone(),
            org_id: self.org_id.clone(),
            project_name: self.project_name.clone(),
            dataset_name: self.dataset_name.clone(),
            description: self.description.clone(),
            metadata: self.metadata.clone(),
            lazy_metadata: self.lazy_metadata.clone(),
            pending_rows: self.pending_rows.clone(),
            active_flush: self.active_flush.clone(),
        }
    }
}

impl<S: SpanSubmitter + DatasetRegistrar + DatasetFetcher + DatasetSummarizer> fmt::Debug
    for Dataset<S>
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Dataset")
            .field("project_name", &self.project_name)
            .field("dataset_name", &self.dataset_name)
            .field("description", &self.description)
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
struct PendingDatasetRows {
    next: u64,
    rows: Vec<(u64, PendingDatasetRow)>,
}

impl PendingDatasetRows {
    fn push(&mut self, row: PendingDatasetRow) {
        self.rows.push((self.next, row));
        self.next += 1;
    }
}

/// A pending dataset row waiting to be submitted.
struct PendingDatasetRow {
    id: String,
    input: Option<Value>,
    expected: Option<Value>,
    metadata: Option<Map<String, Value>>,
    tags: Option<Vec<String>>,
    is_merge: bool,
    is_delete: bool,
}

#[allow(private_bounds)]
impl<S: SpanSubmitter + DatasetRegistrar + DatasetFetcher + DatasetSummarizer + 'static>
    Dataset<S>
{
    /// Ensure the dataset is registered, returning cached metadata.
    async fn ensure_registered(&self) -> Result<&DatasetMetadata> {
        self.lazy_metadata
            .get_or_try_init(|| async {
                let mut request = DatasetRegisterRequest::new(
                    self.project_name.clone(),
                    self.org_name.clone(),
                    self.dataset_name.clone(),
                );
                request.description = self.description.clone();
                request.metadata = self.metadata.clone();

                match self.submitter.register_dataset(&self.token, request).await {
                    Ok(response) => Ok(DatasetMetadata {
                        dataset_id: response.dataset.id,
                        project_id: response.project.id,
                    }),
                    Err(e) => Err(e),
                }
            })
            .await
    }

    /// Get the dataset ID (triggers registration if needed).
    #[must_use = "await or call blocking_wait to obtain the result"]
    pub fn dataset_id(&self) -> crate::Completion<String, crate::BraintrustError> {
        let dataset = self.clone();
        crate::operation::submit(async move {
            Ok(dataset.ensure_registered().await?.dataset_id.clone())
        })
    }

    /// Get the dataset name.
    pub fn dataset_name(&self) -> &str {
        &self.dataset_name
    }

    /// Get the project name.
    pub fn project_name(&self) -> &str {
        &self.project_name
    }

    /// Insert a new record into the dataset.
    ///
    /// Returns the auto-generated record ID.
    pub fn insert(
        &self,
        record: DatasetInsert,
    ) -> crate::Completion<String, crate::BraintrustError> {
        // Queued now, so a flush started after this call includes the row.
        let id = Uuid::new_v4().to_string();
        self.pending_rows.lock().unwrap().push(PendingDatasetRow {
            id: id.clone(),
            input: Some(record.input),
            expected: record.expected,
            metadata: record.metadata,
            tags: record.tags,
            is_merge: false,
            is_delete: false,
        });
        crate::Completion::finished(Ok(id))
    }

    /// Update an existing record by ID (merge semantics).
    ///
    /// Unspecified fields are preserved.
    pub fn update(
        &self,
        id: &str,
        record: impl Into<DatasetFields>,
    ) -> crate::Completion<(), crate::BraintrustError> {
        let record = record.into();
        self.pending_rows.lock().unwrap().push(PendingDatasetRow {
            id: id.to_owned(),
            input: record.input,
            expected: record.expected,
            metadata: record.metadata,
            tags: record.tags,
            is_merge: true,
            is_delete: false,
        });
        crate::Completion::finished(Ok(()))
    }

    /// Delete a record by ID.
    pub fn delete(&self, id: &str) -> crate::Completion<(), crate::BraintrustError> {
        self.pending_rows.lock().unwrap().push(PendingDatasetRow {
            id: id.to_owned(),
            input: None,
            expected: None,
            metadata: None,
            tags: None,
            is_merge: false,
            is_delete: true,
        });
        crate::Completion::finished(Ok(()))
    }

    /// Fetch records with pagination.
    ///
    /// Returns an iterator that fetches records in batches.
    #[must_use = "await or call blocking_wait to obtain the result"]
    pub fn fetch(
        &self,
        batch_size: Option<usize>,
    ) -> crate::Completion<DatasetIterator<S>, crate::BraintrustError> {
        self.fetch_version(batch_size, None)
    }

    pub(crate) fn fetch_version(
        &self,
        batch_size: Option<usize>,
        version: Option<String>,
    ) -> crate::Completion<DatasetIterator<S>, crate::BraintrustError> {
        let dataset = self.clone();
        crate::operation::submit(async move {
            let metadata = dataset.ensure_registered().await?;
            Ok(DatasetIterator::new(
                Arc::clone(&dataset.submitter),
                dataset.token.clone(),
                metadata.dataset_id.clone(),
                batch_size.unwrap_or(1000),
                version,
            ))
        })
    }

    /// Get dataset summary statistics.
    #[must_use = "await or call blocking_wait to obtain the result"]
    pub fn summarize(&self) -> crate::Completion<DatasetSummary, crate::BraintrustError> {
        let dataset = self.clone();
        crate::operation::submit(async move {
            // Flush pending operations first
            dataset.flush().await?;

            let metadata = dataset.ensure_registered().await?;

            // Fetch summary from API
            let response = dataset
                .submitter
                .fetch_dataset_summary(&dataset.token, &metadata.dataset_id)
                .await?;

            Ok(DatasetSummary {
                project_name: response.project_name,
                dataset_name: response.dataset_name,
                project_id: Some(response.project_id),
                dataset_id: Some(response.dataset_id),
                project_url: response.project_url,
                dataset_url: response.dataset_url,
                total_records: response.data_summary.and_then(|ds| ds.total_records),
            })
        })
    }

    /// Flush this dataset's writes made before this call.
    #[must_use = "await or call blocking_wait to observe delivery"]
    pub fn flush(&self) -> crate::Completion<(), crate::BraintrustError> {
        let mut active = self.active_flush.lock().unwrap();
        let cutoff = self.pending_rows.lock().unwrap().next;
        let previous = active
            .take()
            .filter(|flush| flush.clone().now_or_never().is_none());
        let (sender, receiver) = tokio::sync::oneshot::channel();
        *active = Some(async move { receiver.await.ok() }.boxed().shared());
        let dataset = self.clone();
        crate::operation::submit(async move {
            let prior = match previous {
                Some(flush) => flush.await,
                None => None,
            };
            let flush = match dataset.flush_through(cutoff).await {
                Ok(flush) => flush,
                Err(error) => {
                    if let Some(prior) = prior {
                        let _ = sender.send(prior);
                    }
                    return Err(error);
                }
            };
            let result = prior.unwrap_or(Ok(())).and(flush.await.map(|_| ()));
            let _ = sender.send(result.clone());
            result.map_err(Into::into)
        })
    }

    async fn flush_through(
        &self,
        cutoff: u64,
    ) -> Result<crate::Completion<crate::FlushReport, crate::FlushError>> {
        let dataset = self;
        let metadata = dataset.ensure_registered().await?;
        let (flush, writes) = {
            let mut pending = dataset.pending_rows.lock().unwrap();
            let mut writes = Vec::new();
            let count = pending.rows.partition_point(|(index, _)| *index < cutoff);
            // Keep draining and submitting in the same critical section
            // so concurrent flushes cannot reorder dataset rows.
            for (_, row) in pending.rows.drain(..count) {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs_f64();

                let payload = SpanPayload {
                    row_id: row.id.clone(),
                    span_id: row.id,
                    is_merge: row.is_merge,
                    span_components: None,
                    org_id: dataset.org_id.clone(),
                    org_name: Some(dataset.org_name.clone()),
                    project_name: Some(dataset.project_name.clone()),
                    input: row.input,
                    output: None,
                    expected: row.expected,
                    error: None,
                    scores: None,
                    metadata: row.metadata,
                    metrics: None,
                    tags: row.tags,
                    context: Some(serde_json::json!({
                        "calendar_time": now,
                    })),
                    span_attributes: if row.is_delete {
                        Some(crate::types::SpanAttributes {
                            name: None,
                            span_type: None,
                            purpose: None,
                            extra: {
                                let mut map = std::collections::HashMap::new();
                                map.insert("_object_delete".to_string(), Value::Bool(true));
                                map
                            },
                        })
                    } else {
                        None
                    },
                    extra: std::collections::HashMap::new(),
                };

                let parent_info = ParentSpanInfo::Dataset {
                    object_id: metadata.dataset_id.clone(),
                };

                writes.push(dataset.submitter.submit(
                    Credential::token_value(dataset.token.clone()),
                    payload,
                    Some(parent_info),
                    None,
                ));
            }

            (dataset.submitter.flush(), writes)
        };
        Ok(crate::operation::submit(async move {
            let (barrier, writes) =
                futures::join!(flush, crate::logger::pending_auth::summarize(writes));
            let report = barrier?;
            writes?;
            Ok(report)
        }))
    }
}

// ============================================================================
// DatasetIterator
// ============================================================================

/// Iterator for fetching dataset records with pagination.
#[allow(private_bounds)]
pub struct DatasetIterator<S: DatasetFetcher> {
    state: Arc<Mutex<DatasetIteratorState<S>>>,
    sequence: crate::operation::Sequence,
}
struct DatasetIteratorState<S: DatasetFetcher> {
    fetcher: Arc<S>,
    token: String,
    dataset_id: String,
    batch_size: usize,
    cursor: Option<String>,
    /// Every cursor accepted so far, so a cycle of cursors cannot loop forever.
    seen: std::collections::HashSet<String>,
    version: Option<String>,
    buffer: VecDeque<DatasetRecord>,
    done: bool,
}

#[allow(private_bounds)]
impl<S: DatasetFetcher + 'static> DatasetIteratorState<S> {
    fn new(
        fetcher: Arc<S>,
        token: String,
        dataset_id: String,
        batch_size: usize,
        version: Option<String>,
    ) -> Self {
        Self {
            fetcher,
            token,
            dataset_id,
            batch_size,
            cursor: None,
            seen: Default::default(),
            version,
            buffer: VecDeque::new(),
            done: false,
        }
    }

    /// Get the next record, fetching a new batch if needed.
    async fn next(&mut self) -> Result<Option<DatasetRecord>> {
        loop {
            if let Some(record) = self.buffer.pop_front() {
                return Ok(Some(record));
            }
            if self.done {
                return Ok(None);
            }
            let query = BTQLQuery {
                version: self.version.clone(),
                query: BTQLQueryInner {
                    from: format!("dataset('{}')", self.dataset_id),
                    limit: Some(self.batch_size),
                    cursor: self.cursor.clone(),
                },
            };
            let response = self
                .fetcher
                .fetch_dataset_records(&self.token, query)
                .await?;
            // An empty cursor ends the read, as in the shared BTQL response.
            let cursor = response.cursor.filter(|cursor| !cursor.is_empty());
            if let Some(cursor) = &cursor {
                // A repeated cursor, adjacent or not, would read the same
                // pages forever. The state is unchanged, so a retry resumes.
                if self.seen.contains(cursor) {
                    return Err(crate::BraintrustError::Background(
                        "dataset pagination cursor did not advance".into(),
                    ));
                }
                self.seen.insert(cursor.clone());
            }
            self.cursor = cursor;
            self.done = self.cursor.is_none();
            self.buffer.extend(response.data);
        }
    }
}
#[allow(private_bounds)]
impl<S: DatasetFetcher + 'static> DatasetIterator<S> {
    fn new(
        fetcher: Arc<S>,
        token: String,
        dataset_id: String,
        batch_size: usize,
        version: Option<String>,
    ) -> Self {
        Self {
            state: Arc::new(Mutex::new(DatasetIteratorState::new(
                fetcher, token, dataset_id, batch_size, version,
            ))),
            sequence: crate::operation::Sequence::default(),
        }
    }
    /// Issue the next page or buffered-record operation immediately.
    // This asynchronous cursor cannot implement the synchronous Iterator contract.
    #[allow(clippy::should_implement_trait)]
    #[must_use = "await or call blocking_wait to read the record"]
    pub fn next(&mut self) -> crate::Completion<Option<DatasetRecord>, crate::BraintrustError> {
        let state = self.state.clone();
        self.sequence
            .submit(async move { state.lock().await.next().await })
    }
    /// Collect remaining records on the shared executor.
    #[must_use = "await or call blocking_wait to obtain the result"]
    pub fn collect(self) -> crate::Completion<Vec<DatasetRecord>, crate::BraintrustError> {
        let state = self.state;
        self.sequence.submit(async move {
            let mut state = state.lock().await;
            let mut records = Vec::new();
            while let Some(row) = state.next().await? {
                records.push(row);
            }
            Ok(records)
        })
    }
}

impl DatasetRecord {
    /// Return the id.
    pub fn id(&self) -> &str {
        &self.id
    }
    /// Return the input.
    pub fn input(&self) -> Option<&Value> {
        self.input.as_ref()
    }
    /// Return the expected.
    pub fn expected(&self) -> Option<&Value> {
        self.expected.as_ref()
    }
    /// Return the metadata.
    pub fn metadata(&self) -> Option<&Map<String, Value>> {
        self.metadata.as_ref()
    }
    /// Return the tags.
    pub fn tags(&self) -> Option<&Vec<String>> {
        self.tags.as_ref()
    }
    /// Return the xact id.
    pub fn xact_id(&self) -> Option<&str> {
        self.xact_id.as_deref()
    }
    /// Return the created.
    pub fn created(&self) -> Option<&str> {
        self.created.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dataset_insert_accepts_explicit_null_input() {
        let record = DatasetInsert::builder().input(Value::Null).build();
        assert_eq!(record.input(), &Value::Null);
    }

    #[test]
    fn test_dataset_insert_builder_works() {
        let result = DatasetInsert::builder()
            .input(serde_json::json!({"question": "What is 2+2?"}))
            .expected(serde_json::json!({"answer": "4"}))
            .tag("math")
            .tag("addition")
            .metadata_entry("difficulty", serde_json::json!("easy"))
            .build();

        assert!(result.input().is_object());
        let insert = result;
        assert!(insert.input.is_object());
        assert!(insert.expected.is_some());
        assert_eq!(insert.tags.as_ref().map(|t| t.len()), Some(2));
    }

    #[test]
    fn test_dataset_summary_getters() {
        let mut summary = DatasetSummary::new("project".to_string(), "dataset".to_string());
        summary.project_id = Some("proj-id".to_string());
        summary.dataset_id = Some("ds-id".to_string());
        summary.total_records = Some(100);

        assert_eq!(summary.project_name(), "project");
        assert_eq!(summary.dataset_name(), "dataset");
        assert_eq!(summary.project_id(), Some("proj-id"));
        assert_eq!(summary.dataset_id(), Some("ds-id"));
        assert_eq!(summary.total_records(), Some(100));
    }
}
