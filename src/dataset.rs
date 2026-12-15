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
use crate::internal::write_outcome::WriteOutcome;
use crate::internal::writes::{Write, Writes};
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
            writes: Default::default(),
            deliveries: Default::default(),
            registered: Default::default(),
        })
    }
}

// ============================================================================
// Dataset
// ============================================================================

/// A dataset for storing test/evaluation data.
///
/// Datasets are lazily registered with the API on first use.
///
/// # Writes
///
/// [`insert`](Self::insert), [`update`](Self::update) and
/// [`delete`](Self::delete) reserve delivery capacity when they are called, so
/// a full delivery queue rejects the write immediately instead of buffering it.
/// Accepted rows are sent in call order as soon as the dataset is registered,
/// without waiting for a flush, and dropping the dataset does not discard them.
/// If registration fails, accepted rows wait for a later write or another
/// call such as `flush` to register the dataset.
///
/// [`flush`](Self::flush) waits for every write made through this dataset (or
/// its clones) before the call and reports any that failed. A successful flush
/// means Braintrust accepted those rows; reads may take a moment longer to
/// include them. [`summarize`](Self::summarize) and
/// [`DatasetCaseSource`](crate::eval::DatasetCaseSource)'s live reads flush first,
/// so they reflect earlier writes. To read a fixed snapshot, pass a version to
/// `DatasetCaseSource`: a pinned version selects existing data and does not
/// include later writes.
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
    /// Writes in call order, so rows are submitted in order and a flush covers
    /// every write started before it.
    writes: Arc<Writes>,
    deliveries: Arc<std::sync::Mutex<Deliveries>>,
    /// Notified when registration succeeds.
    registered: Arc<tokio::sync::Notify>,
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
            writes: self.writes.clone(),
            deliveries: self.deliveries.clone(),
            registered: self.registered.clone(),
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

/// Failures kept for the next flush before older ones are only counted.
const MAX_RETAINED_FAILURES: usize = 1024;

/// The delivery result of a flush, shared with a flush that overlaps it so a
/// failure one of them takes is reported by both. Registration errors are not
/// shared: each flush keeps its own.
type DatasetFlush = futures::future::Shared<
    futures::future::BoxFuture<'static, Option<std::result::Result<(), crate::FlushError>>>,
>;

/// Delivery outcomes of this dataset's writes that no flush has reported yet.
/// Successful deliveries are dropped once seen, so only writes in flight
/// (bounded by delivery capacity) and unreported failures are kept.
#[derive(Default)]
struct Deliveries {
    /// Ordered by write index: writes start and are added under this lock.
    entries: VecDeque<(u64, Delivery)>,
    /// Failures beyond the retention limit, counted against the cutoff of the
    /// earliest open flush that covers them.
    dropped: std::collections::BTreeMap<u64, u64>,
    /// Failures beyond the retention limit that no open flush covers yet.
    uncovered: u64,
    /// The latest flush, which a flush that overlaps it reports along with its
    /// own writes.
    active: Option<DatasetFlush>,
}
enum Delivery {
    Pending(crate::Completion<crate::DeliveryReceipt, crate::WriteError>),
    Failed(crate::WriteError),
}
impl Deliveries {
    fn push(
        &mut self,
        index: u64,
        delivery: crate::Completion<crate::DeliveryReceipt, crate::WriteError>,
    ) {
        self.prune();
        self.entries.push_back((index, Delivery::Pending(delivery)));
    }
    /// Drop delivered writes and keep failures, without waiting.
    fn prune(&mut self) {
        let mut failures = 0;
        let mut dropped = Vec::new();
        self.entries.retain_mut(|(index, delivery)| {
            if let Delivery::Pending(completion) = delivery {
                match completion.now_or_never() {
                    None => return true,
                    Some(Ok(_)) => return false,
                    Some(Err(error)) => *delivery = Delivery::Failed(error),
                }
            }
            failures += 1;
            if failures > MAX_RETAINED_FAILURES {
                dropped.push(*index);
                return false;
            }
            true
        });
        for index in dropped {
            match self.dropped.range_mut(index + 1..).next() {
                Some((_, count)) => *count += 1,
                None => self.uncovered += 1,
            }
        }
    }
    /// Open a flush of the writes started before `cutoff`, which covers every
    /// dropped failure no open flush covers yet.
    fn open(&mut self, cutoff: u64) {
        *self.dropped.entry(cutoff).or_default() += std::mem::take(&mut self.uncovered);
    }
    /// Take the outcomes of writes started before `cutoff`, with the number of
    /// their failures beyond the retention limit.
    fn take_before(
        &mut self,
        cutoff: u64,
    ) -> (
        Vec<crate::Completion<crate::DeliveryReceipt, crate::WriteError>>,
        u64,
    ) {
        let count = self.entries.partition_point(|(index, _)| *index < cutoff);
        let taken = self
            .entries
            .drain(..count)
            .map(|(_, delivery)| match delivery {
                Delivery::Pending(completion) => completion,
                Delivery::Failed(error) => crate::Completion::finished(Err(error)),
            })
            .collect();
        // Keys at or before `cutoff` belong to this flush or to earlier ones
        // that ended without taking their writes.
        let mut later = self.dropped.split_off(&cutoff);
        let at_cutoff = later.remove(&cutoff).unwrap_or(0);
        let earlier: u64 = std::mem::replace(&mut self.dropped, later)
            .into_values()
            .sum();
        (taken, earlier + at_cutoff)
    }
}

/// A dataset row change waiting for registration before it is submitted.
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
    /// Ensure the dataset is registered, returning cached metadata. Success wakes
    /// writes waiting after an earlier failed attempt.
    async fn ensure_registered(&self) -> Result<&DatasetMetadata> {
        let registered = self.register().await;
        if registered.is_ok() {
            self.registered.notify_waiters();
        }
        registered
    }

    async fn register(&self) -> Result<&DatasetMetadata> {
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
    /// Returns the auto-generated record ID once delivery capacity is reserved.
    /// A full delivery queue rejects the insert immediately; [`Self::flush`]
    /// reports whether an accepted row was delivered.
    pub fn insert(
        &self,
        record: DatasetInsert,
    ) -> crate::Completion<String, crate::BraintrustError> {
        let id = Uuid::new_v4().to_string();
        self.submit_row(
            PendingDatasetRow {
                id: id.clone(),
                input: Some(record.input),
                expected: record.expected,
                metadata: record.metadata,
                tags: record.tags,
                is_merge: false,
                is_delete: false,
            },
            id,
        )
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
        self.submit_row(
            PendingDatasetRow {
                id: id.to_owned(),
                input: record.input,
                expected: record.expected,
                metadata: record.metadata,
                tags: record.tags,
                is_merge: true,
                is_delete: false,
            },
            (),
        )
    }

    /// Delete a record by ID.
    pub fn delete(&self, id: &str) -> crate::Completion<(), crate::BraintrustError> {
        self.submit_row(
            PendingDatasetRow {
                id: id.to_owned(),
                input: None,
                expected: None,
                metadata: None,
                tags: None,
                is_merge: false,
                is_delete: true,
            },
            (),
        )
    }

    /// Reserve delivery capacity now, then submit the row in call order once the
    /// dataset is registered. The completion resolves once capacity is reserved.
    fn submit_row<T: Send + 'static>(
        &self,
        row: PendingDatasetRow,
        value: T,
    ) -> crate::Completion<T, crate::BraintrustError> {
        let outcome = WriteOutcome::default();
        // Admit the write, start it and record its delivery under the
        // deliveries lock, which a flush captures its cutoff and barrier under,
        // so every write falls wholly before or after each flush.
        let (reservation, write) = {
            let mut deliveries = self.deliveries.lock().unwrap();
            let reservation = match self.submitter.reserve_pending(1) {
                Ok(reservation) => reservation,
                Err(error) => return crate::Completion::rejected(error),
            };
            let write = self.writes.start();
            deliveries.push(write.index(), outcome.observe());
            (reservation, write)
        };
        let dataset = self.clone();
        // Accepted work continues without an observer; flush reports its outcome.
        drop(crate::operation::submit(async move {
            let submitted = dataset
                .submit_admitted(row, &write, reservation, outcome.clone())
                .await;
            if let Err(error) = &submitted {
                // The row never reached the queue; report why at the next flush.
                outcome.finish(Err(crate::WriteError::Delivery(Arc::new(
                    crate::DeliveryError {
                        source: anyhow::anyhow!(error.to_string()),
                    },
                ))));
            }
            drop(write);
            submitted
        }));
        crate::Completion::finished(Ok(value))
    }

    /// Registration for a write. A failed attempt is not the row's failure: the
    /// row waits until a later write or a call such as [`Self::flush`]
    /// registers the dataset.
    async fn registered_for_write(&self) -> DatasetMetadata {
        loop {
            let retried = self.registered.notified();
            tokio::pin!(retried);
            retried.as_mut().enable();
            if let Ok(metadata) = self.ensure_registered().await {
                return metadata.clone();
            }
            retried.await;
        }
    }

    async fn submit_admitted(
        &self,
        row: PendingDatasetRow,
        write: &Write,
        reservation: Option<crate::logger::pending_auth::Reservation>,
        outcome: WriteOutcome,
    ) -> Result<()> {
        let prepare = async {
            // Let later writes retry registration while earlier rows wait for it.
            let metadata = self.registered_for_write().await;
            write.wait_for_earlier().await;
            Ok(metadata)
        };
        let metadata = match &reservation {
            Some(reservation) => reservation.wait(prepare).await?,
            None => prepare.await?,
        };
        let payload = self.row_payload(row);
        let parent_info = ParentSpanInfo::Dataset {
            object_id: metadata.dataset_id,
        };
        let credential = Credential::token_value(self.token.clone());
        match reservation {
            Some(reservation) => reservation.publish(|capacity| {
                Ok(vec![self.submitter.submit_reserved(
                    credential,
                    payload,
                    Some(parent_info),
                    Some(outcome),
                    capacity.ok_or_else(|| {
                        crate::BraintrustError::Background("missing pending capacity".into())
                    })?,
                )])
            }),
            None => {
                let write =
                    self.submitter
                        .submit(credential, payload, Some(parent_info), Some(outcome));
                match write.submission() {
                    Ok(()) => Ok(()),
                    Err(error) => Err(error.clone().into()),
                }
            }
        }
    }

    fn row_payload(&self, row: PendingDatasetRow) -> SpanPayload {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        SpanPayload {
            row_id: row.id.clone(),
            span_id: Some(row.id),
            is_merge: row.is_merge,
            feedback: None,
            span_components: None,
            org_id: self.org_id.clone(),
            org_name: Some(self.org_name.clone()),
            project_name: Some(self.project_name.clone()),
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
            span_attributes: row.is_delete.then(|| crate::types::SpanAttributes {
                name: None,
                span_type: None,
                purpose: None,
                extra: std::collections::HashMap::from([(
                    "_object_delete".to_string(),
                    Value::Bool(true),
                )]),
            }),
            extra: std::collections::HashMap::new(),
        }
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

    /// Wait for this dataset's writes made before this call and report any that
    /// failed. Writes made after the call belong to a later flush.
    #[must_use = "await or call blocking_wait to observe delivery"]
    pub fn flush(&self) -> crate::Completion<(), crate::BraintrustError> {
        let (cutoff, barrier, previous, sender) = {
            let mut deliveries = self.deliveries.lock().unwrap();
            // Writes are admitted and started under the deliveries lock, so the
            // cutoff and barrier cover the same writes.
            let cutoff = self.writes.cutoff();
            // A client that tracks writes waiting for login captures them now.
            let barrier = self
                .submitter
                .tracks_pending()
                .then(|| self.submitter.flush());
            deliveries.open(cutoff);
            let previous = deliveries
                .active
                .take()
                .filter(|flush| flush.clone().now_or_never().is_none());
            let (sender, receiver) = tokio::sync::oneshot::channel();
            deliveries.active = Some(async move { receiver.await.ok() }.boxed().shared());
            (cutoff, barrier, previous, sender)
        };
        let dataset = self.clone();
        crate::operation::submit(async move {
            // Report an overlapping flush's failures too, since it may have
            // taken failed writes this flush also covers.
            let prior = match previous {
                Some(flush) => flush.await,
                None => None,
            };
            if let Err(error) = dataset.ensure_registered().await {
                if let Some(prior) = prior {
                    let _ = sender.send(prior);
                }
                return Err(error);
            }
            dataset.writes.wait(cutoff).await;
            let (writes, dropped) = dataset.deliveries.lock().unwrap().take_before(cutoff);
            let barrier = barrier.unwrap_or_else(|| dataset.submitter.flush());
            let (barrier, writes) =
                futures::join!(barrier, crate::logger::pending_auth::summarize(writes));
            // Each covered row's own outcome reports its delivery, so the
            // barrier, which waits for the same rows, only adds errors that are
            // not row failures.
            let barrier = match barrier {
                Err(crate::FlushError::Delivery(_)) => Ok(()),
                barrier => barrier.map(|_| ()),
            };
            let result = [
                prior.unwrap_or(Ok(())),
                barrier,
                writes.map(|_| ()),
                dropped_failures(dropped),
            ]
            .into_iter()
            .reduce(combine_flushes)
            .unwrap_or(Ok(()));
            let _ = sender.send(result.clone());
            result.map_err(Into::into)
        })
    }
}

/// Report failures dropped past the retention limit, which kept no cause.
fn dropped_failures(count: u64) -> std::result::Result<(), crate::FlushError> {
    if count == 0 {
        return Ok(());
    }
    Err(crate::FlushError::Delivery(crate::FlushFailure {
        failed: count,
        cause: Arc::new(crate::DeliveryError {
            source: anyhow::anyhow!("{count} dataset writes failed after earlier failures"),
        }),
    }))
}

/// Combine flush results, adding failed writes and keeping the first cause.
fn combine_flushes(
    first: std::result::Result<(), crate::FlushError>,
    second: std::result::Result<(), crate::FlushError>,
) -> std::result::Result<(), crate::FlushError> {
    match (first, second) {
        (Ok(()), second) => second,
        (Err(crate::FlushError::Delivery(mut first)), Err(crate::FlushError::Delivery(second))) => {
            first.failed += second.failed;
            Err(crate::FlushError::Delivery(first))
        }
        (Err(crate::FlushError::Delivery(_)), Err(second)) => Err(second),
        (first, _) => first,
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

    fn failure() -> crate::WriteError {
        crate::WriteError::Delivery(Arc::new(crate::DeliveryError {
            source: anyhow::anyhow!("rejected"),
        }))
    }

    #[test]
    fn deliveries_drop_successes_and_count_failures_beyond_the_retention_limit() {
        let mut deliveries = Deliveries::default();
        let (sender, pending) = crate::Completion::pair();
        deliveries.push(0, pending);
        deliveries.push(
            1,
            crate::Completion::finished(Ok(crate::DeliveryReceipt::new())),
        );
        for index in 2..(MAX_RETAINED_FAILURES as u64 + 4) {
            deliveries.push(index, crate::Completion::finished(Err(failure())));
        }
        deliveries.prune();
        // The delivered write is gone; the in-flight one and retained failures stay.
        assert_eq!(deliveries.entries.len(), MAX_RETAINED_FAILURES + 1);
        assert_eq!(deliveries.uncovered, 2);
        drop(sender);
        deliveries.open(u64::MAX);
        let (taken, dropped) = deliveries.take_before(u64::MAX);
        assert_eq!((taken.len(), dropped), (MAX_RETAINED_FAILURES + 1, 2));
        assert_eq!(deliveries.take_before(u64::MAX).1, 0);
    }

    #[test]
    fn dropped_failures_count_toward_the_flush_that_covers_them() {
        let max = MAX_RETAINED_FAILURES as u64;
        let mut deliveries = Deliveries::default();
        let (sender, pending) = crate::Completion::pair();
        deliveries.push(0, pending);
        for index in 1..=max {
            deliveries.push(index, crate::Completion::finished(Err(failure())));
        }
        let cutoff = max + 1;
        deliveries.open(cutoff);
        // Later writes fail past the retention limit; they belong to a later flush.
        for index in cutoff..cutoff + 3 {
            deliveries.push(index, crate::Completion::finished(Err(failure())));
        }
        // The earliest write fails too, pushing a covered failure past the limit.
        sender.send(Err(failure())).unwrap();
        deliveries.prune();
        let (taken, dropped) = deliveries.take_before(cutoff);
        assert_eq!((taken.len() as u64, dropped), (max, 1));
        deliveries.open(u64::MAX);
        let (taken, dropped) = deliveries.take_before(u64::MAX);
        assert_eq!((taken.len(), dropped), (0, 3));
    }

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
