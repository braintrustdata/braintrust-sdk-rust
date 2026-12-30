use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::{json, Map, Value};

use crate::api::env_config::{self, Ambient};
use crate::error::Result;
use crate::ids::{RowId, SpanId, TraceId};
use crate::internal::write_outcome::WriteOutcome;
use crate::log_queue::Credential;
use crate::span_components::{project_logs_identifier, SpanComponents};
use crate::types::{
    accepts_custom_span_attribute, ParentSpanInfo, ParentSpanRepr, SpanAttributes, SpanEventData,
    SpanObjectType, SpanPayload, SpanPosition, SpanType,
};

mod ci_environment;

/// Event data for span and experiment logging. All fields are optional.
/// Multiple calls to `log()` will merge data.
///
/// Use `SpanLog::builder()` to construct instances.
#[derive(bon::Builder, Clone, Default)]
#[builder(derive(Clone))]
#[non_exhaustive]
pub struct SpanLog {
    /// Score values. Each must have a nonblank name and a finite value within
    /// `0..=1`; see [`InvalidScore`](crate::InvalidScore).
    #[builder(field)]
    pub(crate) scores: Option<HashMap<String, f64>>,
    #[builder(field)]
    pub(crate) metadata: Option<Map<String, Value>>,
    #[builder(field)]
    pub(crate) metrics: Option<HashMap<String, f64>>,
    /// Tags for categorization.
    #[builder(field)]
    pub(crate) tags: Option<Vec<String>>,
    /// Arbitrary passthrough key/values for `span_attributes` (the `extra` map).
    #[builder(field)]
    pub(crate) span_attributes_extra: Option<HashMap<String, Value>>,
    #[builder(into)]
    pub(crate) name: Option<String>,
    #[builder(into)]
    pub(crate) input: Option<Value>,
    #[builder(into)]
    pub(crate) output: Option<Value>,
    /// Expected output for comparison (used in evaluations).
    #[builder(into)]
    pub(crate) expected: Option<Value>,
    /// Error that occurred during execution.
    #[builder(into)]
    pub(crate) error: Option<Value>,
    /// Context must be a JSON object or null, as required by the logging API.
    /// Pass `None` to send an explicit JSON null; omit this setter to leave context unchanged.
    ///
    /// ```
    /// use braintrust_sdk_rust::SpanLog;
    /// use serde_json::{json, Map};
    ///
    /// let event = SpanLog::builder()
    ///     .context(Map::from_iter([("source".into(), json!("example"))]))
    ///     .build();
    /// let cleared = SpanLog::builder().context(None).build();
    /// ```
    ///
    /// Scalars and arrays are rejected at compile time:
    ///
    /// ```compile_fail
    /// use braintrust_sdk_rust::SpanLog;
    /// let event = SpanLog::builder().context("invalid").build();
    /// ```
    ///
    /// ```compile_fail
    /// use braintrust_sdk_rust::SpanLog;
    /// let event = SpanLog::builder().context(serde_json::json!([1, 2])).build();
    /// ```
    #[builder(with = |context: impl Into<Option<Map<String, Value>>>| {
        context.into().map_or(Value::Null, Value::Object)
    })]
    pub(crate) context: Option<Value>,
    /// Override for the auto-injected `context.span_origin`.
    pub(crate) span_origin: Option<SpanOrigin>,
    /// Disable automatically generated origin fields, including configured overrides.
    #[builder(default, with = || true)]
    pub(crate) skip_span_origin: bool,
}

impl SpanLog {
    /// Apply the shared score rule before any part of this event is queued.
    pub(crate) fn check_scores(&self) -> std::result::Result<(), crate::InvalidScore> {
        crate::score::check_all(self.scores.as_ref())
    }
}

impl<S: span_log_builder::State> SpanLogBuilder<S> {
    /// Set multiple scores at once, replacing earlier ones.
    ///
    /// Each score must have a nonblank name and a finite value within `0..=1`.
    /// A logging call whose event breaks this rule is rejected as a whole with
    /// [`InvalidScore`](crate::InvalidScore), and nothing from it is queued.
    pub fn scores(mut self, scores: HashMap<String, f64>) -> Self {
        self.scores = Some(scores);
        self
    }

    /// Add a single score. It must have a nonblank name and a finite value
    /// within `0..=1`; see [`scores`](Self::scores).
    pub fn score(mut self, key: impl Into<String>, value: f64) -> Self {
        self.scores
            .get_or_insert_with(HashMap::new)
            .insert(key.into(), value);
        self
    }

    /// Set the metadata map.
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

    /// Set the metrics map.
    pub fn metrics(mut self, metrics: HashMap<String, f64>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Add a single metric.
    pub fn metric(mut self, key: impl Into<String>, value: f64) -> Self {
        self.metrics
            .get_or_insert_with(HashMap::new)
            .insert(key.into(), value);
        self
    }

    /// Set multiple tags at once.
    pub fn tags(mut self, tags: Vec<String>) -> Self {
        self.tags = Some(tags);
        self
    }

    /// Add a single tag for categorization.
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.get_or_insert_with(Vec::new).push(tag.into());
        self
    }

    /// Set the full custom `span_attributes` map (the fields alongside
    /// name/type/purpose). Replaces any custom attributes set by prior calls.
    ///
    /// Keys `name`, `type` and `purpose` are ignored with a warning: they belong
    /// to the span's canonical fields. Use [`SpanLogBuilder::name`] to rename a
    /// span.
    pub fn span_attributes(mut self, mut extra: HashMap<String, Value>) -> Self {
        extra.retain(|key, _| accepts_custom_span_attribute(key));
        self.span_attributes_extra = Some(extra);
        self
    }

    /// Add a single custom key/value to `span_attributes`.
    ///
    /// Keys `name`, `type` and `purpose` are ignored with a warning, as for
    /// [`SpanLogBuilder::span_attributes`].
    pub fn span_attribute(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        let key = key.into();
        let extra = self.span_attributes_extra.get_or_insert_with(HashMap::new);
        if accepts_custom_span_attribute(&key) {
            extra.insert(key, value.into());
        }
        self
    }
}

#[async_trait]
pub(crate) trait SpanSubmitter: Send + Sync {
    /// Attempt admission immediately and observe the logical batch outcome.
    fn submit(
        &self,
        credential: Credential,
        payload: SpanPayload,
        parent_info: Option<ParentSpanInfo>,
        outcome: Option<WriteOutcome>,
    ) -> crate::Completion<crate::DeliveryReceipt, crate::WriteError>;

    /// Reserve capacity for `rows` rows that are published together.
    fn reserve_pending(
        &self,
        rows: usize,
    ) -> Result<Option<crate::logger::pending_auth::Reservation>> {
        self.reserve_pending_with_extra(rows, 0)
    }

    /// Include extra rows only if an earlier reservation may delay publication.
    fn reserve_pending_with_extra(
        &self,
        _rows: usize,
        _extra_if_waiting: usize,
    ) -> Result<Option<crate::logger::pending_auth::Reservation>> {
        Ok(None)
    }

    fn submit_reserved(
        &self,
        credential: Credential,
        payload: SpanPayload,
        parent_info: Option<ParentSpanInfo>,
        outcome: Option<WriteOutcome>,
        _capacity: &mut crate::log_queue::engine::PendingCapacity,
    ) -> crate::Completion<crate::DeliveryReceipt, crate::WriteError> {
        self.submit(credential, payload, parent_info, outcome)
    }

    /// Submit related rows, such as one feedback call's, so they are admitted
    /// together. Submitters without a shared queue submit them in order.
    fn submit_group(
        &self,
        credential: Credential,
        payloads: Vec<SpanPayload>,
        parent_info: Option<ParentSpanInfo>,
        mut capacity: Option<&mut crate::log_queue::engine::PendingCapacity>,
    ) -> Vec<crate::Completion<crate::DeliveryReceipt, crate::WriteError>> {
        payloads
            .into_iter()
            .map(|payload| match capacity.as_deref_mut() {
                Some(capacity) => self.submit_reserved(
                    credential.clone(),
                    payload,
                    parent_info.clone(),
                    None,
                    capacity,
                ),
                None => self.submit(credential.clone(), payload, parent_info.clone(), None),
            })
            .collect()
    }

    fn tracks_pending(&self) -> bool {
        false
    }

    /// Watch writes made through this submitter from now on, keeping the
    /// first failure even after the write is gone from the queue.
    fn watch_failures(&self) -> Option<Arc<crate::log_queue::observation::FailureWatch>> {
        None
    }

    /// Report a write rejected before anything was reserved or queued, such as
    /// for an invalid score, to failure watches.
    fn report_rejected(&self, _error: &crate::WriteError) {}

    /// Client provenance defaults shared by every span factory.
    fn span_origin_defaults(&self) -> (Option<SpanOriginEnvironment>, Option<SpanOrigin>) {
        (None, None)
    }

    /// Derive an independent delivery observer for a newly built resource.
    fn for_resource(self: Arc<Self>, _org_id: &str) -> Arc<Self> {
        self
    }

    /// Flush all queued span data through to the server.
    fn flush(&self) -> crate::Completion<crate::FlushReport, crate::FlushError>;
}

#[derive(Debug)]
#[allow(private_bounds)]
pub struct SpanBuilder<S: SpanSubmitter> {
    name: Option<String>,
    dataset_record_origin: Option<crate::types::DatasetRecordOrigin>,
    submitter: Arc<S>,
    credential: Credential,
    org_id: String,
    org_name: Option<String>,
    project_name: Option<String>,
    parent_info: Option<ParentSpanInfo>,
    span_type: SpanTypeChoice,
    /// The category a root span gets when its type is not chosen explicitly.
    default_root_type: SpanType,
    purpose: Option<String>,
    start_time_override: Option<f64>,
    created_at: Option<chrono::DateTime<chrono::Utc>>,
    environment: Option<SpanOriginEnvironment>,
    span_id_override: Option<SpanId>,
    root_span_id_override: Option<TraceId>,
    row_id_override: Option<RowId>,
    span_origin: Option<SpanOrigin>,
    span_attributes_extra: HashMap<String, Value>,
}

impl<S: SpanSubmitter> Clone for SpanBuilder<S> {
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            dataset_record_origin: self.dataset_record_origin.clone(),
            submitter: Arc::clone(&self.submitter),
            credential: self.credential.clone(),
            org_id: self.org_id.clone(),
            org_name: self.org_name.clone(),
            project_name: self.project_name.clone(),
            parent_info: self.parent_info.clone(),
            span_type: self.span_type.clone(),
            default_root_type: self.default_root_type.clone(),
            purpose: self.purpose.clone(),
            start_time_override: self.start_time_override,
            created_at: self.created_at,
            environment: self.environment.clone(),
            span_id_override: self.span_id_override.clone(),
            root_span_id_override: self.root_span_id_override.clone(),
            row_id_override: self.row_id_override.clone(),
            span_origin: self.span_origin.clone(),
            span_attributes_extra: self.span_attributes_extra.clone(),
        }
    }
}

/// How a [`SpanBuilder`] chooses its span's category.
#[derive(Debug, Clone)]
enum SpanTypeChoice {
    /// A root span gets the builder's default root type; a child gets none.
    Default,
    /// Exactly this category, or none.
    Explicit(Option<SpanType>),
}

/// Small options bag identifying the environment that produced a span.
///
/// Use the constructor so future options can be added:
///
/// ```
/// use braintrust_sdk_rust::SpanOriginEnvironment;
/// let environment = SpanOriginEnvironment::new("test", Some("test-environment"));
/// assert_eq!(environment.environment_type(), Some("test"));
/// assert_eq!(environment.name(), Some("test-environment"));
/// ```
///
/// ```compile_fail
/// use braintrust_sdk_rust::SpanOriginEnvironment;
/// let _ = SpanOriginEnvironment { environment_type: Some("test".into()), name: None };
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SpanOriginEnvironment {
    environment_type: Option<String>,
    name: Option<String>,
    ci: Option<ci_environment::CiEnvironment>,
}

impl SpanOriginEnvironment {
    pub fn new(environment_type: impl Into<String>, name: Option<impl Into<String>>) -> Self {
        Self {
            environment_type: Some(environment_type.into()),
            name: name.map(Into::into),
            ci: None,
        }
    }

    /// The environment type, written as `span_origin.environment.type`.
    pub fn environment_type(&self) -> Option<&str> {
        self.environment_type.as_deref()
    }

    /// The environment name, written as `span_origin.environment.name`.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }
}

/// Overrides for the auto-injected `context.span_origin` object.
///
/// By default the SDK stamps `context.span_origin` with
/// `name = "braintrust.sdk.rust"`, `version = <crate version>`, and
/// `instrumentation = { "name": "braintrust-rust-sdk" }`. Set any of these fields
/// to replace the corresponding default. Fields left as `None` keep the default.
///
/// Any explicit `span_origin` values already present in a span's `context` take
/// precedence over these overrides, which in turn take precedence over the
/// built-in defaults.
///
/// ```
/// use braintrust_sdk_rust::{SpanOrigin, SpanOriginEnvironment};
/// let origin = SpanOrigin::builder()
///     .name("test-instrumentation").version("1.0")
///     .instrumentation("test-plugin")
///     .environment(SpanOriginEnvironment::new("test", Some("test-environment")))
///     .build();
/// assert_eq!(origin.name(), Some("test-instrumentation"));
/// assert_eq!(origin.version(), Some("1.0"));
/// assert_eq!(origin.instrumentation(), Some("test-plugin"));
/// assert!(origin.environment().is_some());
/// assert_eq!(SpanOrigin::builder().build(), SpanOrigin::default());
/// ```
///
/// ```compile_fail
/// use braintrust_sdk_rust::SpanOrigin;
/// let mut origin = SpanOrigin::default();
/// origin.name = Some("other".into());
/// ```
#[derive(bon::Builder, Clone, Debug, Default, PartialEq, Eq)]
pub struct SpanOrigin {
    /// Overrides `span_origin.name` (e.g. `"braintrust.plugin.codex"`).
    #[builder(into)]
    name: Option<String>,
    /// Overrides `span_origin.version` (e.g. a plugin version).
    #[builder(into)]
    version: Option<String>,
    /// Overrides `span_origin.instrumentation.name`.
    #[builder(into)]
    instrumentation: Option<String>,
    /// Overrides `span_origin.environment`.
    environment: Option<SpanOriginEnvironment>,
}

impl SpanOrigin {
    /// Return the name override.
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }
    /// Return the version override.
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }
    /// Return the instrumentation name override.
    pub fn instrumentation(&self) -> Option<&str> {
        self.instrumentation.as_deref()
    }
    /// Return the environment override.
    pub fn environment(&self) -> Option<&SpanOriginEnvironment> {
        self.environment.as_ref()
    }
}

#[allow(private_bounds)]
impl<S: SpanSubmitter> SpanBuilder<S> {
    pub(crate) fn dataset_record_origin(
        mut self,
        origin: crate::types::DatasetRecordOrigin,
    ) -> Self {
        self.dataset_record_origin = Some(origin);
        self
    }

    /// Set the span name.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }
    pub(crate) fn new(
        submitter: Arc<S>,
        token: impl Into<String>,
        org_id: impl Into<String>,
    ) -> Self {
        Self::new_with_credential(submitter, Credential::token_value(token.into()), org_id)
    }

    pub(crate) fn new_with_credential(
        submitter: Arc<S>,
        credential: Credential,
        org_id: impl Into<String>,
    ) -> Self {
        let (environment, span_origin) = submitter.span_origin_defaults();
        Self {
            name: None,
            dataset_record_origin: None,
            submitter,
            credential,
            org_id: org_id.into(),
            org_name: None,
            project_name: None,
            parent_info: None,
            span_type: SpanTypeChoice::Default,
            default_root_type: SpanType::Task,
            purpose: None,
            start_time_override: None,
            created_at: None,
            environment,
            span_id_override: None,
            root_span_id_override: None,
            row_id_override: None,
            span_origin,
            span_attributes_extra: HashMap::new(),
        }
    }

    pub fn start_time(mut self, start_time: f64) -> Self {
        self.start_time_override = Some(start_time);
        self
    }

    /// Set the row's creation timestamp for a span recorded from historical data.
    ///
    /// This timestamp is used by queries over `created`. Use [Self::start_time]
    /// to set the independent span timing metric.
    pub fn created_at(mut self, created_at: chrono::DateTime<chrono::Utc>) -> Self {
        self.created_at = Some(created_at);
        self
    }

    /// Use a caller-chosen span ID for a NEW span instead of a generated one.
    ///
    /// Use this to deterministically re-create a span (e.g. when replaying a
    /// journal) so the re-emit references the same span. Generated IDs are
    /// W3C-form; a legacy ID is written verbatim but cannot be carried in W3C
    /// trace context.
    pub fn span_id(mut self, span_id: SpanId) -> Self {
        self.span_id_override = Some(span_id);
        self
    }

    /// Use a caller-chosen trace ID, written as `root_span_id`, for a NEW root
    /// span instead of a generated one.
    ///
    /// This applies only to a root span. A span built with a
    /// [parent span](ParentSpanInfo::span) always joins the parent's trace, and
    /// this value is ignored with a warning.
    pub fn root_span_id(mut self, root_span_id: TraceId) -> Self {
        self.root_span_id_override = Some(root_span_id);
        self
    }

    /// Use a caller-chosen row ID for a NEW span instead of a random UUIDv4.
    ///
    /// The ID identifies a row within its destination and organization. A new
    /// span's initial write is not a merge and can replace an existing row with
    /// that ID. To merge into an existing row, use
    /// [`BraintrustClient::update_span`](crate::BraintrustClient::update_span).
    pub fn row_id(mut self, row_id: RowId) -> Self {
        self.row_id_override = Some(row_id);
        self
    }

    /// Override the auto-injected `context.span_origin` for spans built by this builder.
    ///
    /// A per-span [`SpanLog::span_origin`](crate::SpanLog) override, if provided,
    /// takes precedence over this builder-level default.
    pub fn span_origin(mut self, origin: SpanOrigin) -> Self {
        self.span_origin = Some(origin);
        self
    }

    /// Add a single custom key/value to `span_attributes` for spans built by this
    /// builder. Custom attributes from [`SpanLog`] are merged on top.
    ///
    /// Keys `name`, `type` and `purpose` are ignored with a warning: they belong
    /// to the span's canonical fields. Use [`SpanBuilder::name`],
    /// [`SpanBuilder::span_type`] and [`SpanBuilder::purpose`] instead.
    pub fn span_attribute(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        let key = key.into();
        if accepts_custom_span_attribute(&key) {
            self.span_attributes_extra.insert(key, value.into());
        }
        self
    }

    /// Set the full custom `span_attributes` map for spans built by this builder.
    ///
    /// Canonical keys are ignored, as for [`SpanBuilder::span_attribute`].
    pub fn span_attributes(mut self, mut extra: HashMap<String, Value>) -> Self {
        extra.retain(|key, _| accepts_custom_span_attribute(key));
        self.span_attributes_extra = extra;
        self
    }

    pub fn org_name(mut self, org_name: impl Into<String>) -> Self {
        self.org_name = Some(org_name.into());
        self
    }

    pub fn project_name(mut self, project_name: impl Into<String>) -> Self {
        self.project_name = Some(project_name.into());
        self
    }

    pub fn parent_info(mut self, parent: ParentSpanInfo) -> Self {
        self.parent_info = Some(parent);
        self
    }

    /// Set the span's category, written as `span_attributes.type`, or pass
    /// `None` to write no category.
    ///
    /// Without this call a root span gets its factory's default: `task` for
    /// spans from a [`BraintrustClient`](crate::BraintrustClient) and `eval`
    /// for spans from an [`Experiment`](crate::Experiment). A span with a
    /// span parent ([`ParentSpanInfo::span`]) has no category by default.
    ///
    /// ```
    /// # fn example(builder: braintrust_sdk_rust::SpanBuilder) {
    /// use braintrust_sdk_rust::SpanType;
    /// let tool = builder.clone().span_type(SpanType::Tool).build();
    /// let untyped = builder.span_type(None).build();
    /// # }
    /// ```
    pub fn span_type(mut self, span_type: impl Into<Option<SpanType>>) -> Self {
        self.span_type = SpanTypeChoice::Explicit(span_type.into());
        self
    }

    /// Set the category a root span gets when [`Self::span_type`] is not called.
    pub(crate) fn default_root_type(mut self, span_type: SpanType) -> Self {
        self.default_root_type = span_type;
        self
    }

    pub fn purpose(mut self, purpose: impl Into<String>) -> Self {
        self.purpose = Some(purpose.into());
        self
    }

    pub fn environment(
        mut self,
        environment_type: impl Into<String>,
        name: Option<impl Into<String>>,
    ) -> Self {
        self.environment = Some(SpanOriginEnvironment::new(environment_type, name));
        self
    }

    pub fn build(self) -> SpanHandle<S> {
        use std::time::{SystemTime, UNIX_EPOCH};

        // Identities are fixed at creation and reused for every write. A root
        // span starts a new trace whose ID is distinct from the span's own ID.
        let row_id = self.row_id_override.unwrap_or_else(RowId::generate);
        let span_id = self.span_id_override.unwrap_or_else(SpanId::generate);
        let parent_span = self
            .parent_info
            .as_ref()
            .and_then(|parent| Some((parent.span_id()?, parent.root_span_id()?)));
        let position = match parent_span {
            Some((parent_span_id, root_span_id)) => {
                if self.root_span_id_override.is_some() {
                    tracing::warn!(
                        "ignoring root_span_id override for a span with a parent span; it joins the parent's trace"
                    );
                }
                SpanPosition {
                    span_id,
                    root_span_id: root_span_id.clone(),
                    span_parents: Some(vec![parent_span_id.clone()]),
                }
            }
            _ => SpanPosition {
                span_id,
                root_span_id: self.root_span_id_override.unwrap_or_else(TraceId::generate),
                span_parents: None,
            },
        };
        let span_type_explicit = matches!(&self.span_type, SpanTypeChoice::Explicit(_));
        let span_type = match self.span_type {
            SpanTypeChoice::Explicit(span_type) => span_type,
            SpanTypeChoice::Default => position
                .span_parents
                .is_none()
                .then_some(self.default_root_type),
        };
        let start_time = self.start_time_override.or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .ok()
        });

        // Extract propagated_event from parent if available
        let propagated_event = self
            .parent_info
            .as_ref()
            .and_then(ParentSpanInfo::propagated_event)
            .cloned();

        SpanHandle {
            submitter: Arc::clone(&self.submitter),
            credential: self.credential,
            parent_info: self.parent_info,
            row_id: row_id.clone(),
            position: position.clone(),
            inner: Arc::new(Mutex::new(SpanData {
                row_id: row_id.into(),
                position: Some(position),
                has_flushed: false,
                org_id: self.org_id,
                org_name: self.org_name,
                project_name: self.project_name,
                start_time,
                created_at: self.created_at,
                span_type,
                span_type_explicit,
                purpose: self.purpose,
                name: self.name,
                dataset_record_origin: self.dataset_record_origin,
                environment: self.environment,
                span_origin: self.span_origin,
                span_attributes_extra: self.span_attributes_extra,
                propagated_event,
                ..Default::default()
            })),
        }
    }
}

/// A live span. Clones share one span: logging through any clone merges into the
/// same row, and ending any clone ends it for all of them.
///
/// # Lifecycle
///
/// - A span ends only when [`SpanHandle::end`] is called. Dropping handles neither
///   ends the span nor cancels writes it has already submitted, so a span whose
///   handles are all dropped without `end` keeps its last logged data and has no
///   end time.
/// - `end` is idempotent. The first call fixes the end time and submits the final
///   snapshot. Later calls observe that same write. Logging after `end` is ignored
///   with a warning, and finishing a parent does not finish its children.
/// - Each returned [`Completion`](crate::Completion) only observes an outcome.
///   Dropping it does not cancel the accepted write.
/// - Delivery failures reach whoever awaits the write's completion or a later
///   `flush`. If the SDK runtime stops, pending completions report
///   [`ExecutionError::WorkerLost`](crate::ExecutionError::WorkerLost) instead of
///   waiting forever.
///
/// For a scope that always ends its root span, including when the callback
/// panics, use [`Experiment::traced`](crate::Experiment::traced).
#[allow(private_bounds)]
pub struct SpanHandle<S: SpanSubmitter> {
    submitter: Arc<S>,
    credential: Credential,
    parent_info: Option<ParentSpanInfo>,
    /// Identities fixed at creation, accessible without locking.
    row_id: RowId,
    position: SpanPosition,
    inner: Arc<Mutex<SpanData>>,
}

impl<S: SpanSubmitter> std::fmt::Debug for SpanHandle<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpanHandle")
            .field("row_id", &self.row_id)
            .finish_non_exhaustive()
    }
}

impl<S: SpanSubmitter> Clone for SpanHandle<S> {
    fn clone(&self) -> Self {
        Self {
            submitter: Arc::clone(&self.submitter),
            credential: self.credential.clone(),
            parent_info: self.parent_info.clone(),
            row_id: self.row_id.clone(),
            position: self.position.clone(),
            inner: Arc::clone(&self.inner),
        }
    }
}

#[allow(private_bounds)]
impl<S: SpanSubmitter> SpanHandle<S> {
    /// The stored row's ID, targeted by feedback and updates.
    pub fn row_id(&self) -> &RowId {
        &self.row_id
    }

    /// This span's ID within its trace.
    pub fn span_id(&self) -> &SpanId {
        &self.position.span_id
    }

    /// The trace's ID, written as `root_span_id`. For a root span it differs
    /// from [`Self::span_id`] unless the span was given legacy IDs.
    pub fn root_span_id(&self) -> &TraceId {
        &self.position.root_span_id
    }

    /// Check the scores a snapshot would record: the event's own and any the
    /// span inherits from its parent's propagated event, which are merged over
    /// the span's data in every snapshot. A failure is reported to failure
    /// watches before it is returned.
    fn check_scores(
        &self,
        inner: &SpanData,
        event: Option<&SpanLog>,
    ) -> std::result::Result<(), crate::WriteError> {
        let checked = event.map_or(Ok(()), SpanLog::check_scores).and_then(|()| {
            match &inner.propagated_event {
                Some(propagated) => {
                    let mut inherited = crate::types::SpanEventData::default();
                    inherited.apply_propagated_event(propagated);
                    crate::score::check_all(inherited.scores.as_ref())
                }
                None => Ok(()),
            }
        });
        checked.map_err(|invalid| {
            let error = crate::WriteError::InvalidScore(invalid);
            self.submitter.report_rejected(&error);
            error
        })
    }

    /// Log event data to this span. All fields are optional.
    /// Multiple calls will merge data (later values overwrite earlier ones).
    /// Each call attempts admission immediately. Await the returned token for full
    /// delivery; ignoring it leaves accepted work running automatically.
    ///
    /// An event with an invalid score is rejected when this is called with
    /// [`WriteError::InvalidScore`](crate::WriteError::InvalidScore). None of
    /// that event is merged into the span or queued. Scores the span inherits
    /// from its parent's propagated event are checked the same way, here and
    /// by [`end`](Self::end), since every snapshot records them.
    pub fn log(
        &self,
        event: SpanLog,
    ) -> crate::Completion<crate::DeliveryReceipt, crate::WriteError> {
        self.log_with_default_span_type(event, None)
    }

    pub(crate) fn log_with_default_span_type(
        &self,
        event: SpanLog,
        default_span_type: Option<SpanType>,
    ) -> crate::Completion<crate::DeliveryReceipt, crate::WriteError> {
        let mut inner = self
            .inner
            .lock()
            .expect("span mutex should not be poisoned");
        if let Err(error) = self.check_scores(&inner, Some(&event)) {
            return crate::Completion::rejected(error);
        }
        if inner.end_time.is_some() {
            tracing::warn!(row_id = %self.row_id, "ignoring mutation of a finished span");
            return crate::Completion::finished(Ok(crate::DeliveryReceipt::new()));
        }
        if let Some(span_type) = default_span_type.filter(|_| !inner.span_type_explicit) {
            inner.span_type = Some(span_type);
        }
        apply_span_log_to_data(&mut inner, event);
        let payload = current_span_payload(&mut inner);
        let completion = self.submitter.submit(
            self.credential.clone(),
            payload,
            self.parent_info.clone(),
            None,
        );
        if completion.is_ok() {
            inner.has_flushed = true;
        }
        completion
    }

    /// Submit an already-finished event as one snapshot.
    pub(crate) fn log_and_end(
        &self,
        event: SpanLog,
        end_time: f64,
        capacity: Option<&mut crate::log_queue::engine::PendingCapacity>,
    ) -> crate::Completion<crate::DeliveryReceipt, crate::WriteError> {
        let mut inner = self
            .inner
            .lock()
            .expect("span mutex should not be poisoned");
        if let Some(outcome) = &inner.end_outcome {
            return outcome.observe();
        }
        if let Err(error) = self.check_scores(&inner, Some(&event)) {
            return crate::Completion::rejected(error);
        }
        let outcome = WriteOutcome::default();
        apply_span_log_to_data(&mut inner, event);
        inner.end_time = Some(end_time);
        let payload = current_span_payload(&mut inner);
        let completion = if let Some(capacity) = capacity {
            self.submitter.submit_reserved(
                self.credential.clone(),
                payload,
                self.parent_info.clone(),
                Some(outcome.clone()),
                capacity,
            )
        } else {
            self.submitter.submit(
                self.credential.clone(),
                payload,
                self.parent_info.clone(),
                Some(outcome.clone()),
            )
        };
        if completion.is_ok() {
            inner.has_flushed = true;
            inner.end_outcome = Some(outcome);
        }
        completion
    }

    /// Log feedback on this span's row, including after the span has ended.
    ///
    /// Scores, expected and tags are merged into the row without changing its
    /// span, root span or parents, and a comment is recorded as a comment on
    /// it; see [`Feedback`](crate::Feedback). Feedback with an invalid score
    /// or nothing to record is rejected when this is called, and nothing from
    /// it is queued. Otherwise its rows are admitted together, after writes
    /// reserved earlier on the same client such as an update still waiting
    /// for login, and the completion resolves once they are admitted. The
    /// span keeps the feedback's scores, expected and tags, so a later
    /// [`log`](Self::log) or [`end`](Self::end) does not undo them, while a
    /// value that a later `log` sets wins over the feedback's, even if the
    /// feedback is still waiting. Feedback that fails leaves the span
    /// unchanged. Use [`flush`](Self::flush) to wait for delivery.
    ///
    /// Ingest keys do not support feedback: the SDK warns once and drops it,
    /// leaving the span unchanged.
    pub fn log_feedback(
        &self,
        feedback: crate::Feedback,
    ) -> crate::Completion<(), crate::BraintrustError>
    where
        S: 'static,
    {
        if self.credential.ingest_key().is_some() {
            return crate::feedback::drop_unsupported();
        }
        if let Err(error) = feedback.validate() {
            if let crate::BraintrustError::InvalidScore(invalid) = &error {
                self.submitter
                    .report_rejected(&crate::WriteError::InvalidScore(invalid.clone()));
            }
            return crate::Completion::rejected(error);
        }
        // Only delayed feedback may have to resend a snapshot.
        let reservation = match self
            .submitter
            .reserve_pending_with_extra(feedback.row_count(), 1)
        {
            Ok(reservation) => reservation,
            Err(error) => return crate::Completion::rejected(error),
        };
        let Some(reservation) = reservation else {
            return finished(self.publish_feedback(None, feedback, None));
        };
        if reservation.is_turn() {
            // Nothing reserved earlier is waiting, so admit the rows now, in
            // call order with this span's own writes.
            return finished(self.publish_feedback(Some(reservation), feedback, None));
        }
        // The span takes the values only once the rows are admitted, so
        // feedback that fails leaves it unchanged. Note how far it had been
        // edited, so values it logs meanwhile stay newer than the feedback's.
        let edits = self
            .inner
            .lock()
            .expect("span mutex should not be poisoned")
            .edits;
        let span = self.clone();
        crate::operation::submit(async move {
            // Queue after writes reserved before this call, so an earlier
            // update cannot land after this feedback and overwrite it.
            reservation.wait_turn().await?;
            span.publish_feedback(Some(reservation), feedback, Some(edits))
        })
    }

    /// Publish feedback rows and, once they are admitted, merge the
    /// feedback's values into the span. `waited_since` is how far the span
    /// had been edited when feedback that had to wait was logged: values
    /// logged since then are newer, so they are kept, and the span's snapshot
    /// is published with the rows and after them, so they stay the newest on
    /// the row and a flush that covers the feedback covers it too.
    fn publish_feedback(
        &self,
        reservation: Option<crate::logger::pending_auth::Reservation>,
        feedback: crate::Feedback,
        waited_since: Option<u64>,
    ) -> std::result::Result<(), crate::BraintrustError> {
        let values = feedback.clone();
        // Hold the span until the rows are admitted, so a snapshot from `log`
        // or `end` cannot be queued between them and the span taking the
        // feedback's values. Lock it before the reservation publishes, the
        // same order `log` and `end` take the span and the pending writes.
        let mut inner = self
            .inner
            .lock()
            .expect("span mutex should not be poisoned");
        let data = &mut *inner;
        crate::feedback::publish_with(
            &*self.submitter,
            reservation,
            move || {
                let target = crate::feedback::FeedbackTarget {
                    row_id: self.row_id.clone(),
                    org_id: data.org_id.clone(),
                    org_name: data.org_name.clone(),
                    project_name: data.project_name.clone(),
                    span_components: None,
                };
                let mut payloads = feedback.into_payloads(target);
                if let Some(since) = waited_since.filter(|since| *since != data.edits) {
                    let mut resent = data.clone();
                    apply_feedback(&mut resent, &values, Some(since));
                    payloads.push(current_span_payload(&mut resent));
                }
                Ok((
                    self.credential.clone(),
                    self.parent_info.clone(),
                    payloads,
                    (data, values),
                ))
            },
            |(data, values)| apply_feedback(data, &values, waited_since),
        )
    }

    /// Flush all queued span data through to Braintrust.
    ///
    /// This does not create a new queued span update. Call [`SpanHandle::log`] or
    /// [`SpanHandle::end`] first to submit changes, then call `flush()` when you need
    /// to ensure the background queue has been processed.
    #[must_use = "await or call blocking_wait to observe delivery"]
    pub fn flush(&self) -> crate::Completion<crate::FlushReport, crate::FlushError> {
        self.submitter.flush()
    }

    /// Finish the span and observe delivery of its final snapshot.
    /// Repeated calls observe the same admitted write, without replaying failures.
    pub fn end(&self) -> crate::Completion<crate::DeliveryReceipt, crate::WriteError> {
        self.end_with_time(epoch_secs())
    }
    /// Finish with a timestamp chosen once. Rejected admission can be retried;
    /// accepted delivery outcomes are retained only by this finished span.
    pub fn end_with_time(
        &self,
        end_time: f64,
    ) -> crate::Completion<crate::DeliveryReceipt, crate::WriteError> {
        let mut inner = self
            .inner
            .lock()
            .expect("span mutex should not be poisoned");
        if let Some(outcome) = &inner.end_outcome {
            return outcome.observe();
        }
        if let Err(error) = self.check_scores(&inner, None) {
            return crate::Completion::rejected(error);
        }
        inner.end_time.get_or_insert(end_time);
        let outcome = WriteOutcome::default();
        let payload = current_span_payload(&mut inner);
        let completion = self.submitter.submit(
            self.credential.clone(),
            payload,
            self.parent_info.clone(),
            Some(outcome.clone()),
        );
        if completion.is_ok() {
            inner.has_flushed = true;
            inner.end_outcome = Some(outcome);
        }
        completion
    }
    /// The span's start time in seconds since the Unix epoch.
    pub fn start_time(&self) -> Option<f64> {
        self.inner
            .lock()
            .expect("span mutex should not be poisoned")
            .start_time
    }
    /// The chosen end time, including while final admission needs retrying.
    pub fn end_time(&self) -> Option<f64> {
        self.inner
            .lock()
            .expect("span mutex should not be poisoned")
            .end_time
    }

    /// Export the span as SpanComponents for passing to other systems or SDKs.
    /// This creates a serializable representation that can be used as a parent span
    /// in another context (e.g., across service boundaries via HTTP headers).
    ///
    /// The export carries the span's row, span and trace IDs, its parents, and any
    /// propagated_event data that should flow to child spans. Its
    /// [`to_str`](SpanComponents::to_str) form is readable by the other
    /// Braintrust SDKs.
    ///
    /// The export of a span logged with an ingest key has a null project, because
    /// only the key determines it. Its children continue the trace in the project
    /// of whoever logs them.
    pub fn export(&self) -> Result<SpanComponents> {
        let inner = self
            .inner
            .lock()
            .expect("span mutex should not be poisoned");

        // Determine object_type and object_id from parent_info if available,
        // otherwise default to ProjectLogs. An ingest key overrides them all.
        let uses_ingest_key = self.credential.ingest_key().is_some();
        let parent = self.parent_info.as_ref().filter(|_| !uses_ingest_key);
        let (object_type, object_id, inherited_compute_object_metadata_args) =
            match parent.map(ParentSpanInfo::repr) {
                Some(ParentSpanRepr::Experiment { object_id }) => {
                    (SpanObjectType::Experiment, Some(object_id.clone()), None)
                }
                Some(ParentSpanRepr::ProjectLogs { object_id }) => {
                    (SpanObjectType::ProjectLogs, Some(object_id.clone()), None)
                }
                Some(ParentSpanRepr::PlaygroundLogs { object_id }) => (
                    SpanObjectType::PlaygroundLogs,
                    Some(object_id.clone()),
                    None,
                ),
                Some(ParentSpanRepr::FullSpan {
                    object_type,
                    object_id,
                    compute_object_metadata_args,
                    ..
                }) => (
                    *object_type,
                    object_id.clone(),
                    compute_object_metadata_args.clone(),
                ),
                // Default to ProjectLogs if no parent
                _ => (SpanObjectType::ProjectLogs, None, None),
            };

        let compute_object_metadata_args = if uses_ingest_key {
            // The other SDKs reject an export with neither an object ID nor these
            // arguments, so name the project as null instead of leaving it out.
            Some(Map::from_iter([
                ("project_name".to_string(), Value::Null),
                ("project_id".to_string(), Value::Null),
            ]))
        } else if object_id.is_none() {
            // A parent logged with an ingest key names no project, so this span is
            // in its own.
            inherited_compute_object_metadata_args
                .filter(|args| {
                    object_type != SpanObjectType::ProjectLogs
                        || project_logs_identifier(None, Some(args)).is_some()
                })
                .or_else(|| {
                    inner.project_name.as_ref().map(|project_name| {
                        let mut args = Map::new();
                        args.insert(
                            "project_name".to_string(),
                            Value::String(project_name.clone()),
                        );
                        args
                    })
                })
        } else {
            inherited_compute_object_metadata_args
        };

        Ok(SpanComponents {
            object_type,
            object_id,
            compute_object_metadata_args,
            row_id: Some(self.row_id.clone()),
            span_id: Some(self.position.span_id.clone()),
            root_span_id: Some(self.position.root_span_id.clone()),
            span_parents: self.position.span_parents.clone(),
            propagated_event: inner.propagated_event.clone(),
        })
    }
}

fn apply_span_log_to_data(inner: &mut SpanData, event: SpanLog) {
    // Note which edit set each score and expected, so feedback logged before
    // it does not replace the newer value once it lands.
    inner.edits += 1;
    if let Some(scores) = &event.scores {
        for name in scores.keys() {
            inner.score_edits.insert(name.clone(), inner.edits);
        }
    }
    if event.expected.is_some() {
        inner.expected_edit = inner.edits;
    }

    macro_rules! replace_if_some {
        ($($field:ident),* $(,)?) => {
            $(
                if let Some(value) = event.$field {
                    inner.$field = Some(value);
                }
            )*
        };
    }

    macro_rules! merge_map_if_some {
        ($($field:ident),* $(,)?) => {
            $(
                if let Some(values) = event.$field {
                    inner.$field.extend(values);
                }
            )*
        };
    }

    replace_if_some!(name, input, output, expected, error, context);
    merge_map_if_some!(scores, metadata, metrics);

    if let Some(tags) = event.tags {
        inner.tags.extend(tags);
    }

    if let Some(span_origin) = event.span_origin {
        inner.span_origin = Some(span_origin);
    }
    inner.skip_span_origin |= event.skip_span_origin;

    if let Some(span_attributes_extra) = event.span_attributes_extra {
        inner.span_attributes_extra.extend(span_attributes_extra);
    }
}

/// Merge feedback's scores, expected and tags into the span, so later
/// snapshots keep them until the span logs newer values. With `since`, a
/// score or expected value logged after that edit is newer and is kept.
fn apply_feedback(inner: &mut SpanData, feedback: &crate::Feedback, since: Option<u64>) {
    let older = |edit: u64| since.is_none_or(|since| edit <= since);
    if let Some(scores) = &feedback.scores {
        for (name, score) in scores {
            if older(inner.score_edits.get(name).copied().unwrap_or(0)) {
                inner.scores.insert(name.clone(), *score);
            }
        }
    }
    if let Some(expected) = feedback.expected.as_ref().filter(|value| !value.is_null()) {
        if older(inner.expected_edit) {
            inner.expected = Some(expected.clone());
        }
    }
    if let Some(tags) = &feedback.tags {
        inner.tags.extend(tags.iter().cloned());
    }
}

fn finished(
    result: std::result::Result<(), crate::BraintrustError>,
) -> crate::Completion<(), crate::BraintrustError> {
    match result {
        Ok(()) => crate::Completion::finished(Ok(())),
        Err(error) => crate::Completion::rejected(error),
    }
}

fn current_span_payload(inner: &mut SpanData) -> SpanPayload {
    if let Some(start) = inner.start_time {
        inner.metrics.entry("start".to_string()).or_insert(start);
    }
    if let Some(end) = inner.end_time {
        inner.metrics.insert("end".to_string(), end);
    }

    inner.clone().into()
}

#[derive(Clone, Default)]
struct SpanData {
    row_id: String,
    position: Option<SpanPosition>,
    has_flushed: bool,
    /// Counts the `log` calls merged into the span, so feedback that waited
    /// can tell which of its values were logged over meanwhile.
    edits: u64,
    /// The edit that last logged each score, and the expected value.
    score_edits: HashMap<String, u64>,
    expected_edit: u64,
    end_outcome: Option<WriteOutcome>,
    org_id: String,
    org_name: Option<String>,
    project_name: Option<String>,
    name: Option<String>,
    span_type: Option<SpanType>,
    span_type_explicit: bool,
    purpose: Option<String>,
    input: Option<Value>,
    output: Option<Value>,
    expected: Option<Value>,
    error: Option<Value>,
    scores: HashMap<String, f64>,
    metadata: Map<String, Value>,
    metrics: HashMap<String, f64>,
    tags: BTreeSet<String>,
    context: Option<Value>,
    environment: Option<SpanOriginEnvironment>,
    span_origin: Option<SpanOrigin>,
    skip_span_origin: bool,
    span_attributes_extra: HashMap<String, Value>,
    start_time: Option<f64>,
    created_at: Option<chrono::DateTime<chrono::Utc>>,
    end_time: Option<f64>,
    propagated_event: Option<Map<String, Value>>,
    dataset_record_origin: Option<crate::types::DatasetRecordOrigin>,
}

impl From<SpanData> for SpanPayload {
    fn from(data: SpanData) -> Self {
        let span_attributes = SpanAttributes {
            name: data.name,
            span_type: data.span_type,
            purpose: data.purpose,
            extra: data.span_attributes_extra,
        };

        // Only include span_attributes if it has meaningful content
        let has_attributes = span_attributes.name.is_some()
            || span_attributes.span_type.is_some()
            || span_attributes.purpose.is_some()
            || !span_attributes.extra.is_empty();

        // Scores and expected are only set by `log` and feedback, after the
        // span inherited its parent's propagated event, so they win over it.
        let own = data
            .propagated_event
            .is_some()
            .then(|| (data.scores.clone(), data.expected.clone()));
        let mut event_data = SpanEventData {
            input: data.input,
            output: data.output,
            expected: data.expected,
            error: data.error,
            scores: (!data.scores.is_empty()).then_some(data.scores),
            metadata: (!data.metadata.is_empty()).then_some(data.metadata),
            metrics: (!data.metrics.is_empty()).then_some(data.metrics),
            tags: (!data.tags.is_empty()).then(|| data.tags.into_iter().collect()),
            context: merge_span_origin_context(
                data.context,
                data.environment.as_ref(),
                data.span_origin.as_ref(),
                data.skip_span_origin,
            ),
            span_attributes: has_attributes.then_some(span_attributes),
            extra: HashMap::new(),
        };

        if let Some(propagated_event) = data.propagated_event {
            event_data.apply_propagated_event(&propagated_event);
        }
        if let Some((scores, expected)) = own {
            if !scores.is_empty() {
                event_data
                    .scores
                    .get_or_insert_with(HashMap::new)
                    .extend(scores);
            }
            if expected.is_some() {
                event_data.expected = expected;
            }
        }

        if let Some(origin) = data.dataset_record_origin {
            event_data
                .extra
                .insert("origin".into(), origin.into_value());
        }

        Self {
            row_id: data.row_id,
            position: data.position,
            created_at: data.created_at,
            is_merge: data.has_flushed, // First flush = false (replace), subsequent = true (merge)
            feedback: None,
            span_components: None,
            org_id: data.org_id,
            org_name: data.org_name,
            project_name: data.project_name,
            input: event_data.input,
            output: event_data.output,
            expected: event_data.expected,
            error: event_data.error,
            scores: event_data.scores,
            metadata: event_data.metadata,
            metrics: event_data.metrics,
            tags: event_data.tags,
            context: event_data.context,
            span_attributes: event_data.span_attributes,
            extra: event_data.extra,
        }
    }
}

pub(crate) fn merge_span_origin_context(
    context: Option<Value>,
    environment: Option<&SpanOriginEnvironment>,
    origin: Option<&SpanOrigin>,
    skip_span_origin: bool,
) -> Option<Value> {
    if skip_span_origin {
        return context;
    }

    let mut base = context.unwrap_or_else(|| json!({}));
    let Some(obj) = base.as_object_mut() else {
        return Some(base);
    };

    let span_origin = obj
        .entry("span_origin")
        .or_insert_with(|| json!({}))
        .as_object_mut();
    let Some(span_origin) = span_origin else {
        return Some(base);
    };

    // Override precedence: values already present in `context.span_origin` win,
    // then the caller-supplied `origin` override, then the built-in defaults.
    let default_name = origin
        .and_then(|o| o.name.clone())
        .unwrap_or_else(|| "braintrust.sdk.rust".to_string());
    let default_version = origin
        .and_then(|o| o.version.clone())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    let default_instrumentation = origin
        .and_then(|o| o.instrumentation.clone())
        .unwrap_or_else(|| "braintrust-rust-sdk".to_string());

    span_origin
        .entry("name")
        .or_insert_with(|| json!(default_name));
    span_origin
        .entry("version")
        .or_insert_with(|| json!(default_version));
    span_origin
        .entry("instrumentation")
        .or_insert_with(|| json!({ "name": default_instrumentation }));

    // The `origin` environment override takes precedence over the builder-level environment.
    let environment = origin.and_then(|o| o.environment.as_ref()).or(environment);

    if !span_origin.contains_key("environment") {
        if let Some(environment) = environment {
            let mut env_obj = Map::new();
            if let Some(environment_type) = &environment.environment_type {
                env_obj.insert("type".to_string(), Value::String(environment_type.clone()));
            }
            if let Some(name) = &environment.name {
                env_obj.insert("name".to_string(), Value::String(name.clone()));
            }
            if let Some(ci) = &environment.ci {
                env_obj.insert("ci".to_string(), json!(ci));
            }
            span_origin.insert("environment".to_string(), Value::Object(env_obj));
        }
    }

    Some(base)
}

/// Detect span-origin environment provenance: `BRAINTRUST_ENVIRONMENT_TYPE`
/// and `_NAME` (from the environment or `.env.braintrust`), then CI, then
/// server platform signals.
pub(crate) fn detect_environment(ambient: &Ambient) -> Option<SpanOriginEnvironment> {
    let explicit = |name| {
        ambient
            .get(name)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    let environment_type = explicit(env_config::ENVIRONMENT_TYPE);
    let name = explicit(env_config::ENVIRONMENT_NAME);
    if environment_type.is_some() || name.is_some() {
        return Some(SpanOriginEnvironment {
            environment_type,
            name,
            ci: None,
        });
    }

    let detected = |environment_type: &str, name: &str| {
        Some(SpanOriginEnvironment::new(environment_type, Some(name)))
    };
    if let Some(name) = first_set(&[
        ("GITHUB_ACTIONS", "github_actions"),
        ("GITLAB_CI", "gitlab_ci"),
        ("CIRCLECI", "circleci"),
        ("BUILDKITE", "buildkite"),
        ("JENKINS_URL", "jenkins"),
        ("JENKINS_HOME", "jenkins"),
        ("TF_BUILD", "azure_pipelines"),
        ("TEAMCITY_VERSION", "teamcity"),
        ("TRAVIS", "travis"),
        ("BITBUCKET_BUILD_NUMBER", "bitbucket"),
    ]) {
        return Some(SpanOriginEnvironment {
            environment_type: Some("ci".to_string()),
            ci: ci_environment::detect(name, env_config::var),
            name: Some(name.to_string()),
        });
    }
    if env_config::var("CI").is_some_and(|value| is_truthy(&value)) {
        return detected("ci", "ci");
    }
    detected_server_environment_name().and_then(|name| detected("server", name))
}

/// The name paired with the first variable that is set and nonblank.
fn first_set<'a>(signals: &[(&str, &'a str)]) -> Option<&'a str> {
    signals
        .iter()
        .find(|(var, _)| env_config::var(var).is_some())
        .map(|&(_, name)| name)
}

/// Whether a nonblank flag value means "on", such as `true` or `1`, rather
/// than `false` or `0`.
fn is_truthy(value: &str) -> bool {
    !["false", "0", "no", "off"]
        .iter()
        .any(|falsy| value.trim().eq_ignore_ascii_case(falsy))
}

fn detected_server_environment_name() -> Option<&'static str> {
    let aws_execution_env = env_config::var("AWS_EXECUTION_ENV").unwrap_or_default();
    first_set(&[("VERCEL", "vercel"), ("NETLIFY", "netlify")])
        .or_else(|| {
            first_set(&[
                ("ECS_CONTAINER_METADATA_URI", "ecs"),
                ("ECS_CONTAINER_METADATA_URI_V4", "ecs"),
            ])
        })
        .or_else(|| aws_execution_env.starts_with("AWS_ECS_").then_some("ecs"))
        .or_else(|| {
            aws_execution_env
                .starts_with("AWS_Lambda_")
                .then_some("aws_lambda")
        })
        .or_else(|| first_set(&[("AWS_LAMBDA_FUNCTION_NAME", "aws_lambda")]))
        .or_else(|| {
            first_set(&[
                ("K_SERVICE", "cloud_run"),
                ("FUNCTION_TARGET", "gcp_functions"),
                ("KUBERNETES_SERVICE_HOST", "kubernetes"),
                ("DYNO", "heroku"),
                ("FLY_APP_NAME", "fly"),
                ("RAILWAY_ENVIRONMENT", "railway"),
                ("RENDER_SERVICE_NAME", "render"),
            ])
        })
}

pub(crate) fn epoch_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{build_test_span, mock_span_builder};
    use crate::ProjectLogsIdentifier;
    use serde_json::json;

    #[test]
    fn rejected_admission_preserves_first_write_and_retryable_final_timestamp() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Submitter {
            reject: AtomicBool,
            accepted: Mutex<Vec<SpanPayload>>,
        }
        #[async_trait]
        impl SpanSubmitter for Submitter {
            fn submit(
                &self,
                _: Credential,
                payload: SpanPayload,
                _: Option<ParentSpanInfo>,
                outcome: Option<WriteOutcome>,
            ) -> crate::Completion<crate::DeliveryReceipt, crate::WriteError> {
                let (sender, mut completion) = crate::Completion::pair();
                let sender = crate::internal::write_outcome::WriteResponder::new(sender, outcome);
                if self.reject.load(Ordering::Relaxed) {
                    completion.record_issuance(Err(crate::EnqueueError::Full.into()));
                } else {
                    self.accepted.lock().unwrap().push(payload);
                    let _ = sender.send(Ok(crate::DeliveryReceipt::new()));
                }
                completion
            }
            fn flush(&self) -> crate::Completion<crate::FlushReport, crate::FlushError> {
                let (sender, completion) = crate::Completion::pair();
                let _ = sender.send(Ok(crate::FlushReport::default()));
                completion
            }
        }
        let submitter = Arc::new(Submitter {
            reject: AtomicBool::new(true),
            accepted: Mutex::new(Vec::new()),
        });
        let span = SpanBuilder::new(submitter.clone(), "token", "org").build();
        assert!(span.log(SpanLog::default()).is_err());
        submitter.reject.store(false, Ordering::Relaxed);
        assert!(span.log(SpanLog::default()).is_ok());
        assert!(
            !submitter.accepted.lock().unwrap()[0].is_merge,
            "rejected writes do not count as a first admission"
        );
        submitter.reject.store(true, Ordering::Relaxed);
        assert!(span.end_with_time(10.0).is_err());
        assert_eq!(span.end_time(), Some(10.0));
        assert_eq!(submitter.accepted.lock().unwrap().len(), 1);
        submitter.reject.store(false, Ordering::Relaxed);
        assert!(span.end_with_time(20.0).is_ok());
        assert!(span.end_with_time(30.0).is_ok());
        let accepted = submitter.accepted.lock().unwrap();
        assert_eq!(accepted.len(), 2);
        assert_eq!(accepted[1].metrics.as_ref().unwrap()["end"], 10.0);
    }

    #[tokio::test]
    async fn span_logs_input_and_output() {
        let (span, collector) = build_test_span();
        span.log(
            SpanLog::builder()
                .input(json!({"input": "hello"}))
                .output(json!({"output": "world"}))
                .build(),
        );
        span.flush().await.expect("flush");

        let spans = collector.spans();
        assert_eq!(spans.len(), 1);
        let captured = &spans[0];
        assert!(captured.payload.input.is_some());
        assert!(captured.payload.output.is_some());
    }

    #[tokio::test]
    async fn span_logs_metadata_and_metrics() {
        let (span, collector) = build_test_span();
        span.log(
            SpanLog::builder()
                .metadata([("foo".to_string(), json!("bar"))].into_iter().collect())
                .metrics(
                    crate::extract_openai_usage(&json!({
                        "usage": {"prompt_tokens": 10, "completion_tokens": 5}
                    }))
                    .to_metrics(),
                )
                .build(),
        );
        span.flush().await.expect("flush");

        let captured = collector.spans().into_iter().next().unwrap();
        let metadata = captured.payload.metadata.unwrap();
        assert_eq!(metadata.get("foo").unwrap(), "bar");
        let metrics = captured.payload.metrics.unwrap();
        assert_eq!(metrics.get("prompt_tokens").copied(), Some(10.0));
        assert_eq!(metrics.get("completion_tokens").copied(), Some(5.0));
        assert_eq!(metrics.get("tokens").copied(), Some(15.0));
    }

    #[tokio::test]
    async fn builder_applies_project_and_parent_info() {
        let (builder, collector) = mock_span_builder();
        let span = builder
            .project_name("demo-project")
            .parent_info(ParentSpanInfo::project_logs("proj-id"))
            .build();
        span.log(SpanLog::builder().input(json!("data")).build());
        span.flush().await.expect("flush");

        let captured = collector.spans().into_iter().next().unwrap();
        assert_eq!(
            captured.payload.project_name.as_deref().expect("project"),
            "demo-project"
        );
        assert_eq!(
            captured.parent,
            Some(ParentSpanInfo::project_logs("proj-id"))
        );
    }

    #[tokio::test]
    async fn span_tags_remain_unique_across_log_updates() {
        let (span, collector) = build_test_span();
        span.log(
            SpanLog::builder()
                .tags(vec!["b".into(), "a".into(), "a".into()])
                .build(),
        );
        span.log(
            SpanLog::builder()
                .tags(vec!["a".into(), "c".into()])
                .build(),
        );
        span.end();
        let captured = collector.spans();
        assert_eq!(
            captured.last().unwrap().payload.tags.as_deref(),
            Some(["a".into(), "b".into(), "c".into()].as_slice())
        );
    }

    #[tokio::test]
    async fn span_logs_scores_expected_and_tags() {
        let (span, collector) = build_test_span();
        span.log(
            SpanLog::builder()
                .output(json!({"answer": "Paris"}))
                .expected(json!({"answer": "Paris"}))
                .scores(
                    [
                        ("accuracy".to_string(), 1.0),
                        ("relevance".to_string(), 0.95),
                    ]
                    .into_iter()
                    .collect(),
                )
                .tags(vec!["geography".to_string(), "qa".to_string()])
                .context(Map::from_iter([("source".into(), json!("test"))]))
                .build(),
        );
        span.flush().await.expect("flush");

        let captured = collector.spans().into_iter().next().unwrap();
        assert_eq!(captured.payload.expected, Some(json!({"answer": "Paris"})));
        let scores = captured.payload.scores.unwrap();
        assert_eq!(scores.get("accuracy").copied(), Some(1.0));
        assert_eq!(scores.get("relevance").copied(), Some(0.95));
        let tags = captured.payload.tags.unwrap();
        assert!(tags.contains(&"geography".to_string()));
        assert!(tags.contains(&"qa".to_string()));
        let context = captured.payload.context.unwrap();
        assert_eq!(context.get("source"), Some(&json!("test")));
        let span_origin = context
            .get("span_origin")
            .and_then(Value::as_object)
            .expect("span_origin");
        assert_eq!(span_origin.get("name"), Some(&json!("braintrust.sdk.rust")));
        assert_eq!(
            span_origin.get("version"),
            Some(&json!(env!("CARGO_PKG_VERSION")))
        );
        assert_eq!(
            span_origin.get("instrumentation"),
            Some(&json!({"name": "braintrust-rust-sdk"}))
        );
    }

    #[test]
    fn span_origin_environment_preserves_name_without_type() {
        let context = merge_span_origin_context(
            Some(json!({})),
            Some(&SpanOriginEnvironment {
                environment_type: None,
                name: Some("staging".to_string()),
                ci: None,
            }),
            None,
            false,
        );

        assert_eq!(
            context
                .as_ref()
                .expect("context")
                .as_object()
                .and_then(|context| context.get("span_origin"))
                .and_then(Value::as_object)
                .and_then(|span_origin| span_origin.get("environment")),
            Some(&json!({"name": "staging"}))
        );
    }

    #[tokio::test]
    async fn span_logs_error() {
        let (span, collector) = build_test_span();
        span.log(
            SpanLog::builder()
                .error(json!({"message": "Something went wrong", "code": 500}))
                .build(),
        );
        span.flush().await.expect("flush");

        let captured = collector.spans().into_iter().next().unwrap();
        assert_eq!(
            captured.payload.error,
            Some(json!({"message": "Something went wrong", "code": 500}))
        );
    }

    #[test]
    fn environment_detection_ignores_blank_and_false_signals() {
        if crate::http::tests::run_isolated(
            "span::tests::environment_detection_ignores_blank_and_false_signals",
        ) {
            return;
        }
        for var in [
            "BRAINTRUST_ENVIRONMENT_TYPE",
            "BRAINTRUST_ENVIRONMENT_NAME",
            "CI",
            "GITHUB_ACTIONS",
            "GITHUB_RUN_ID",
            "GITHUB_RUN_ATTEMPT",
            "GITHUB_SERVER_URL",
            "GITHUB_REPOSITORY",
            "GITHUB_JOB",
            "GITLAB_CI",
            "CIRCLECI",
            "BUILDKITE",
            "JENKINS_URL",
            "JENKINS_HOME",
            "TF_BUILD",
            "TEAMCITY_VERSION",
            "TRAVIS",
            "BITBUCKET_BUILD_NUMBER",
            "VERCEL",
            "NETLIFY",
            "ECS_CONTAINER_METADATA_URI",
            "ECS_CONTAINER_METADATA_URI_V4",
            "AWS_EXECUTION_ENV",
            "AWS_LAMBDA_FUNCTION_NAME",
            "K_SERVICE",
            "FUNCTION_TARGET",
            "KUBERNETES_SERVICE_HOST",
            "DYNO",
            "FLY_APP_NAME",
            "RAILWAY_ENVIRONMENT",
            "RENDER_SERVICE_NAME",
        ] {
            std::env::remove_var(var);
        }
        let dir = std::env::temp_dir().join(format!("braintrust-detect-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let detect = || detect_environment(&Ambient::from_dir(&dir));
        let env = |environment_type: &str, name: &str| {
            Some(SpanOriginEnvironment::new(environment_type, Some(name)))
        };

        std::env::set_var("CI", "");
        std::env::set_var("GITHUB_ACTIONS", " ");
        assert_eq!(detect(), None);
        std::env::set_var("CI", "false");
        assert_eq!(detect(), None);
        std::env::set_var("CI", "0");
        assert_eq!(detect(), None);
        std::env::set_var("CI", "true");
        assert_eq!(detect(), env("ci", "ci"));
        std::env::set_var("GITHUB_ACTIONS", "true");
        assert_eq!(detect(), env("ci", "github_actions"));

        std::env::remove_var("CI");
        std::env::remove_var("GITHUB_ACTIONS");
        std::env::set_var("ECS_CONTAINER_METADATA_URI", "");
        std::env::set_var("AWS_EXECUTION_ENV", "AWS_Lambda_rust");
        assert_eq!(detect(), env("server", "aws_lambda"));

        std::env::remove_var("AWS_EXECUTION_ENV");
        std::fs::write(
            dir.join(env_config::FILE_NAME),
            "GITHUB_ACTIONS=true\nGITHUB_RUN_ID=file-only\n",
        )
        .unwrap();
        assert_eq!(detect(), None, "CI detection must ignore dotenv values");
        std::env::set_var("GITHUB_ACTIONS", "true");
        assert_eq!(
            detect(),
            env("ci", "github_actions"),
            "CI details must ignore dotenv values"
        );
        std::env::remove_var("GITHUB_ACTIONS");

        std::fs::write(
            dir.join(env_config::FILE_NAME),
            "BRAINTRUST_ENVIRONMENT_NAME=from_file\n",
        )
        .unwrap();
        assert_eq!(
            detect(),
            Some(SpanOriginEnvironment {
                environment_type: None,
                name: Some("from_file".into()),
                ci: None,
            })
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn flush_does_not_set_end_metric() {
        let (span, collector) = build_test_span();
        span.log(SpanLog::builder().input(json!({"input": "hello"})).build());
        span.flush().await.expect("flush");

        let captured = collector.spans().into_iter().next().unwrap();
        let metrics = captured.payload.metrics.unwrap_or_default();
        assert!(metrics.contains_key("start"));
        assert!(!metrics.contains_key("end"));
    }

    #[tokio::test]
    async fn end_sets_end_metric_on_flush() {
        let (span, collector) = build_test_span();
        span.end_with_time(123.0);
        span.flush().await.expect("flush");

        let captured = collector.spans().into_iter().next().unwrap();
        let metrics = captured.payload.metrics.unwrap_or_default();
        assert_eq!(metrics.get("end").copied(), Some(123.0));
    }

    #[tokio::test]
    async fn end_is_idempotent() {
        let (span, _collector) = build_test_span();
        let first = span.end_with_time(123.0);
        let second = span.end_with_time(456.0);
        first.await.unwrap();
        second.await.unwrap();
        assert_eq!(span.end_time(), Some(123.0));
    }

    #[tokio::test]
    async fn propagated_event_flows_to_child_span() {
        use crate::types::SpanObjectType;

        // Create a parent span with propagated_event
        let mut parent_propagated = Map::new();
        parent_propagated.insert("parent_key".to_string(), json!("parent_value"));
        parent_propagated.insert("metadata".to_string(), json!({"inherited": "data"}));
        parent_propagated.insert(
            "span_attributes".to_string(),
            json!({"purpose": "scorer", "skip_realtime": true}),
        );

        let parent_info = ParentSpanInfo::span(
            SpanObjectType::ProjectLogs,
            "parent-span-id".parse().unwrap(),
            "root-span-id".parse().unwrap(),
        )
        .object_id("project-123")
        .propagated_event(parent_propagated)
        .build();

        // Build child span with parent
        let (builder, collector) = mock_span_builder();
        let span = builder.parent_info(parent_info).build();

        // Log to the child span
        span.log(SpanLog::builder().input(json!({"child": "input"})).build());

        span.flush().await.expect("flush");

        // Verify propagated_event data was merged into the span
        let captured = collector.spans().into_iter().next().unwrap();

        // Check that metadata from propagated_event is present
        let metadata = captured.payload.metadata.as_ref().unwrap();
        assert_eq!(
            metadata.get("inherited").and_then(|v| v.as_str()),
            Some("data"),
            "Inherited metadata should be present"
        );
        assert_eq!(
            captured
                .payload
                .extra
                .get("parent_key")
                .and_then(|v| v.as_str()),
            Some("parent_value"),
            "Unknown propagated fields should remain top-level extras"
        );
        let span_attributes = captured.payload.span_attributes.as_ref().unwrap();
        assert_eq!(span_attributes.purpose.as_deref(), Some("scorer"));
        assert_eq!(
            span_attributes.extra.get("skip_realtime"),
            Some(&json!(true))
        );
    }

    #[tokio::test]
    async fn span_export_includes_propagated_event() {
        use crate::types::SpanObjectType;

        // Create a span with propagated_event
        let mut propagated = Map::new();
        propagated.insert("test_key".to_string(), json!("test_value"));

        let parent_info = ParentSpanInfo::span(
            SpanObjectType::Experiment,
            "span-456".parse().unwrap(),
            "root-789".parse().unwrap(),
        )
        .object_id("exp-123")
        .propagated_event(propagated)
        .build();

        let (builder, _collector) = mock_span_builder();
        let span = builder.parent_info(parent_info).build();

        // Export the span
        let exported = span.export().unwrap();

        // Verify exported SpanComponents has propagated_event
        assert!(exported.propagated_event.is_some());
        let event = exported.propagated_event.unwrap();
        assert_eq!(
            event.get("test_key").and_then(|v| v.as_str()),
            Some("test_value")
        );
        assert_eq!(
            exported.span_parents,
            Some(vec!["span-456".parse().unwrap()])
        );
    }

    fn id<T: std::str::FromStr>(id: &str) -> T
    where
        T::Err: std::fmt::Debug,
    {
        id.parse().unwrap()
    }

    #[tokio::test]
    async fn caller_supplied_ids_flow_through_to_payload() {
        let (builder, collector) = mock_span_builder();
        let span = builder
            .span_id(id("0123456789abcdef"))
            .root_span_id(id("fedcba9876543210fedcba9876543210"))
            .row_id(id("11111111-2222-3333-4444-555555555555"))
            .project_name("demo")
            .build();
        // Accessors reflect the caller-supplied ids immediately.
        assert_eq!(span.row_id(), "11111111-2222-3333-4444-555555555555");
        assert_eq!(span.span_id(), "0123456789abcdef");
        assert_eq!(span.root_span_id(), "fedcba9876543210fedcba9876543210");

        span.log(SpanLog::builder().input(json!("x")).build());
        span.flush().await.expect("flush");

        let captured = collector.spans().into_iter().next().unwrap();
        assert!(
            !captured.payload.is_merge,
            "custom IDs do not imply a merge"
        );
        let position = captured.payload.position.expect("span position");
        assert_eq!(position.span_id, "0123456789abcdef");
        assert_eq!(position.root_span_id, "fedcba9876543210fedcba9876543210");
        assert_eq!(position.span_parents, None);
        assert_eq!(
            captured.payload.row_id,
            "11111111-2222-3333-4444-555555555555"
        );
    }

    #[tokio::test]
    async fn generated_root_identities_are_distinct_and_w3c() {
        let (span, _collector) = build_test_span();
        assert!(uuid::Uuid::parse_str(span.row_id().as_str()).is_ok());
        assert!(span.span_id().is_w3c());
        assert!(span.root_span_id().is_w3c());
        // The trace ID is a UUIDv7 so traces sort by creation time.
        let trace = uuid::Uuid::parse_str(span.root_span_id().as_str()).unwrap();
        assert_eq!(trace.get_version_num(), 7);
        assert_ne!(span.span_id().as_str(), span.root_span_id().as_str());
        assert_ne!(span.span_id().as_str(), span.row_id().as_str());
    }

    #[tokio::test]
    async fn caller_supplied_ids_roundtrip_through_span_components() {
        let (builder, _collector) = mock_span_builder();
        let span = builder
            .span_id(id("0123456789abcdef"))
            .row_id(id("11111111-2222-3333-4444-555555555555"))
            .project_name("demo")
            .build();

        let exported = span.export().expect("export");
        assert_eq!(exported.span_id.as_ref(), Some(span.span_id()));
        assert_eq!(exported.root_span_id.as_ref(), Some(span.root_span_id()));
        assert_eq!(exported.row_id.as_ref(), Some(span.row_id()));

        // Base64 SpanComponents export/parse must preserve the caller-supplied ids.
        let encoded = exported.to_str();
        let decoded = SpanComponents::parse(&encoded).expect("parse");
        assert_eq!(decoded.span_id, exported.span_id);
        assert_eq!(decoded.root_span_id, exported.root_span_id);
        assert_eq!(decoded.row_id, exported.row_id);
    }

    #[tokio::test]
    async fn child_joins_its_parents_trace() {
        let parent = ParentSpanInfo::span(
            SpanObjectType::ProjectLogs,
            id("aaaaaaaaaaaaaaaa"),
            id("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
        )
        .object_id("proj-1")
        .build();
        let (builder, _collector) = mock_span_builder();
        let child = builder
            .parent_info(parent)
            .span_id(id("cccccccccccccccc"))
            // Ignored: a child always joins its parent's trace.
            .root_span_id(id("dddddddddddddddddddddddddddddddd"))
            .build();

        assert_eq!(child.root_span_id(), "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let exported = child.export().expect("export");
        assert_eq!(exported.span_id.as_ref(), Some(child.span_id()));
        assert_eq!(exported.root_span_id.as_ref(), Some(child.root_span_id()));
        assert_eq!(exported.span_parents, Some(vec![id("aaaaaaaaaaaaaaaa")]));
    }

    #[tokio::test]
    async fn span_origin_override_and_span_attributes_extra_present_in_row() {
        let (span, collector) = build_test_span();
        span.log(
            SpanLog::builder()
                .span_origin(
                    SpanOrigin::builder()
                        .name("braintrust.plugin.codex")
                        .version("9.9.9")
                        .instrumentation("codex-plugin")
                        .build(),
                )
                .span_attribute("session_id", json!("sess-1"))
                .build(),
        );
        span.flush().await.expect("flush");

        let captured = collector.spans().into_iter().next().unwrap();
        let context = captured.payload.context.expect("context");
        let span_origin = context
            .get("span_origin")
            .and_then(Value::as_object)
            .expect("span_origin");
        assert_eq!(
            span_origin.get("name"),
            Some(&json!("braintrust.plugin.codex"))
        );
        assert_eq!(span_origin.get("version"), Some(&json!("9.9.9")));
        assert_eq!(
            span_origin.get("instrumentation"),
            Some(&json!({"name": "codex-plugin"}))
        );

        let attrs = captured.payload.span_attributes.expect("span_attributes");
        assert_eq!(attrs.extra.get("session_id"), Some(&json!("sess-1")));
    }

    #[tokio::test]
    async fn custom_span_attributes_cannot_replace_canonical_fields() {
        let (builder, collector) = mock_span_builder();
        let span = builder
            .name("canonical")
            .span_type(SpanType::Tool)
            .span_attribute("type", "custom")
            .span_attributes(HashMap::from([
                ("name".to_string(), json!("custom")),
                ("builder_key".to_string(), json!(1)),
            ]))
            .build();
        span.log(
            SpanLog::builder()
                .span_attribute("purpose", "custom")
                .span_attributes(HashMap::from([
                    ("type".to_string(), json!("custom")),
                    ("log_key".to_string(), json!(2)),
                ]))
                .build(),
        );
        span.flush().await.expect("flush");

        let captured = collector.spans().into_iter().next().unwrap();
        let attrs = captured.payload.span_attributes.expect("span_attributes");
        assert_eq!(
            serde_json::to_value(&attrs).unwrap(),
            json!({
                "name": "canonical",
                "type": "tool",
                "builder_key": 1,
                "log_key": 2,
            })
        );
    }

    #[tokio::test]
    async fn unknown_span_type_is_written_verbatim() {
        let (builder, collector) = mock_span_builder();
        let span = builder.span_type(SpanType::from("future_category")).build();
        span.end().await.expect("end");

        let captured = collector.spans().into_iter().next().unwrap();
        let attrs = captured.payload.span_attributes.expect("span_attributes");
        assert_eq!(
            attrs.span_type.as_ref().map(SpanType::as_str),
            Some("future_category")
        );
    }

    #[tokio::test]
    async fn only_root_spans_get_the_default_span_type() {
        let parent = ParentSpanInfo::span(
            SpanObjectType::ProjectLogs,
            SpanId::generate(),
            TraceId::generate(),
        )
        .object_id("project")
        .build();
        let (builder, collector) = mock_span_builder();
        let builder = builder.name("span");
        let spans = [
            builder.clone().build(),
            builder.clone().default_root_type(SpanType::Eval).build(),
            builder.clone().span_type(None).build(),
            builder.clone().parent_info(parent.clone()).build(),
            builder
                .parent_info(parent)
                .span_type(SpanType::Tool)
                .build(),
        ];
        for span in &spans {
            span.end().await.expect("end");
        }

        let types: Vec<_> = collector
            .spans()
            .into_iter()
            .map(|captured| {
                let attrs = captured.payload.span_attributes.expect("span_attributes");
                attrs.span_type.map(|span_type| span_type.to_string())
            })
            .collect();
        let expected = [Some("task"), Some("eval"), None, None, Some("tool")];
        assert_eq!(types, expected.map(|name| name.map(str::to_owned)));
    }

    #[tokio::test]
    async fn builder_level_span_origin_is_default_and_overridable_per_span() {
        // Builder-level default applies when the SpanLog does not override.
        let (builder, collector) = mock_span_builder();
        let span = builder
            .span_origin(
                SpanOrigin::builder()
                    .name("braintrust.plugin.default")
                    .build(),
            )
            .build();
        span.log(SpanLog::builder().input(json!("x")).build());
        span.flush().await.expect("flush");
        let captured = collector.spans().into_iter().next().unwrap();
        let name = captured
            .payload
            .context
            .unwrap()
            .get("span_origin")
            .and_then(|o| o.get("name").cloned());
        assert_eq!(name, Some(json!("braintrust.plugin.default")));
    }

    #[tokio::test]
    async fn span_export_includes_compute_object_metadata_args_for_project_logs() {
        let (builder, _collector) = mock_span_builder();
        let span = builder.project_name("demo-project").build();

        let exported = span.export().unwrap();

        assert_eq!(exported.object_type, SpanObjectType::ProjectLogs);
        assert!(exported.object_id.is_none());
        assert_eq!(
            exported.project_logs_identifier(),
            Some(ProjectLogsIdentifier::ProjectName(
                "demo-project".to_string()
            ))
        );
    }
    #[test]
    fn a_finished_event_submits_one_snapshot() {
        let (builder, collector) = crate::test_utils::mock_span_builder();
        let span = builder.build();
        drop(span.log_and_end(SpanLog::default(), 12.0, None));
        span.end_with_time(13.0);
        assert_eq!(collector.spans().len(), 1);
    }
}
