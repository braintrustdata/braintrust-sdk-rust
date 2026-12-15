//! Main Experiment type and implementation.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use futures::FutureExt;
use serde_json::{Map, Value};
use tokio::sync::OnceCell;

use crate::experiments::api::{
    BaseExperimentFetcher, ExperimentComparisonFetcher, ExperimentRegisterRequest,
    ExperimentRegistrar,
};
use crate::experiments::feedback::Feedback;
use crate::experiments::metadata::{
    BaseExperimentInfo, ExportedExperiment, ProjectMetadata, RepoInfo,
};

use crate::experiments::summary::{ExperimentSummary, MetricSummary, ScoreSummary};
use crate::log_queue::Credential;
use crate::span::{SpanBuilder, SpanHandle, SpanLog, SpanSubmitter};
use crate::types::{ParentSpanInfo, SpanAttributes, SpanPayload, SpanType};

/// Metadata from experiment registration, cached after lazy initialization.
#[derive(Debug, Clone)]
pub(crate) struct ExperimentMetadata {
    pub(crate) project_id: String,
    pub(crate) experiment_id: String,
    pub(crate) experiment_name: String,
}

/// Handle to a Braintrust experiment.
///
/// Use this to log evaluation events, create spans, log feedback, and get summaries.
#[allow(private_bounds)]
pub struct Experiment<S: SpanSubmitter> {
    pub(crate) submitter: Arc<S>,
    pub(crate) token: String,
    pub(crate) org_id: String,
    pub(crate) org_name: Option<String>,
    pub(crate) project_name: String,
    pub(crate) experiment_name: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) base_experiment: Option<String>,
    pub(crate) metadata: Option<Map<String, Value>>,
    pub(crate) tags: Option<Vec<String>>,
    pub(crate) public: Option<bool>,
    pub(crate) update: Option<bool>,
    pub(crate) repo_info: Option<RepoInfo>,
    pub(crate) lazy_metadata:
        Arc<OnceCell<Result<ExperimentMetadata, Arc<crate::BraintrustError>>>>,
    /// Last start time for sequential log() calls (stored as bits).
    pub(crate) last_start_time: Arc<AtomicU64>,
    /// Whether start_span() has been called (prevents mixing with log()).
    pub(crate) called_start_span: Arc<AtomicBool>,
    /// Writes started on this experiment, which its flush waits for.
    pub(crate) writes: Arc<Writes>,
}

/// Writes still being submitted, so a flush covers every write started before
/// it, including ones waiting for registration.
#[derive(Default)]
pub(crate) struct Writes {
    state: std::sync::Mutex<(u64, std::collections::BTreeSet<u64>)>,
    finished: tokio::sync::Notify,
}
impl Writes {
    fn start(self: &Arc<Self>) -> Write {
        let mut state = self.state.lock().unwrap();
        let id = state.0;
        state.0 += 1;
        state.1.insert(id);
        Write(self.clone(), id)
    }
    /// Identifies the writes started so far.
    fn cutoff(&self) -> u64 {
        self.state.lock().unwrap().0
    }
    /// Wait until every write started before `cutoff` has been submitted.
    async fn wait(&self, cutoff: u64) {
        loop {
            let finished = self.finished.notified();
            tokio::pin!(finished);
            finished.as_mut().enable();
            if self
                .state
                .lock()
                .unwrap()
                .1
                .first()
                .is_none_or(|id| *id >= cutoff)
            {
                return;
            }
            finished.await;
        }
    }
}
/// Held by a write until its row has been submitted, however it ends.
struct Write(Arc<Writes>, u64);
impl Drop for Write {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().1.remove(&self.1);
        self.0.finished.notify_waiters();
    }
}

/// Options for `Experiment::log_with_options`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExperimentLogOptions {
    allow_concurrent_with_spans: bool,
}

impl ExperimentLogOptions {
    /// Allow top-level `log` on an experiment that has also started spans.
    ///
    /// Rarely needed: it lets separate code paths log rows directly while
    /// others trace spans on the same experiment.
    pub fn allow_concurrent_with_spans(mut self, allow: bool) -> Self {
        self.allow_concurrent_with_spans = allow;
        self
    }
}

/// The text of a panic payload, for recording on the span the panic ended.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    match (
        payload.downcast_ref::<&str>(),
        payload.downcast_ref::<String>(),
    ) {
        (Some(message), _) => format!("callback panicked: {message}"),
        (_, Some(message)) => format!("callback panicked: {message}"),
        _ => "callback panicked".to_owned(),
    }
}

impl<S: SpanSubmitter> Clone for Experiment<S> {
    fn clone(&self) -> Self {
        Self {
            submitter: Arc::clone(&self.submitter),
            token: self.token.clone(),
            org_id: self.org_id.clone(),
            org_name: self.org_name.clone(),
            project_name: self.project_name.clone(),
            experiment_name: self.experiment_name.clone(),
            description: self.description.clone(),
            base_experiment: self.base_experiment.clone(),
            update: self.update,
            repo_info: self.repo_info.clone(),
            metadata: self.metadata.clone(),
            tags: self.tags.clone(),
            public: self.public,
            lazy_metadata: self.lazy_metadata.clone(),
            last_start_time: self.last_start_time.clone(),
            called_start_span: self.called_start_span.clone(),
            writes: self.writes.clone(),
        }
    }
}

#[allow(private_bounds)]
impl<
        S: SpanSubmitter
            + ExperimentRegistrar
            + BaseExperimentFetcher
            + ExperimentComparisonFetcher
            + 'static,
    > Experiment<S>
{
    /// Log an event to the experiment, creating and ending a span internally.
    ///
    /// Returns the span ID which can be used with `log_feedback()`.
    ///
    /// An event is rejected when this is called, with
    /// [`BraintrustError::LogMixedWithSpans`](crate::BraintrustError::LogMixedWithSpans)
    /// and nothing queued, if [`start_span`](Self::start_span) or
    /// [`traced`](Self::traced) was already called on this experiment. Log on
    /// the span instead, or see [`Self::log_with_options`].
    pub fn log(&self, event: SpanLog) -> crate::Completion<String, crate::BraintrustError> {
        self.log_with_options(event, ExperimentLogOptions::default())
    }

    /// [`Self::log`] with options, such as
    /// [`ExperimentLogOptions::allow_concurrent_with_spans`].
    pub fn log_with_options(
        &self,
        event: SpanLog,
        options: ExperimentLogOptions,
    ) -> crate::Completion<String, crate::BraintrustError> {
        if self.called_start_span.load(Ordering::Acquire) && !options.allow_concurrent_with_spans {
            return crate::Completion::rejected(crate::BraintrustError::LogMixedWithSpans);
        }
        let reservation = match self.submitter.reserve_pending() {
            Ok(reservation) => reservation,
            Err(error) => return crate::Completion::rejected(error),
        };
        let experiment = self.clone();
        let write = self.writes.start();
        crate::operation::submit(async move {
            let metadata = experiment
                .prepare_write(&write, reservation.as_ref())
                .await?;
            let _write = write;

            // Create a span for this log event
            let start_time = f64::from_bits(experiment.last_start_time.load(Ordering::Acquire));
            let start_time = if start_time == 0.0 {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs_f64())
                    .unwrap_or(0.0)
            } else {
                start_time
            };

            let span = experiment.create_internal_span(&metadata, start_time).await;

            // Get the row_id before logging - it's stable from span creation
            let row_id = span.row_id().to_string();

            // End the span now, so a later flush sends nothing that could
            // overwrite feedback logged against it.
            let end_time = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            if let Some(reservation) = reservation {
                reservation.publish(|capacity| {
                    let capacity = capacity.ok_or_else(|| {
                        crate::BraintrustError::Background("missing pending capacity".into())
                    })?;
                    Ok(vec![span.log_and_end(event, end_time, Some(capacity))])
                })?;
            } else {
                drop(span.log_and_end(event, end_time, None));
            }
            // The next log() call starts where this one ended.
            experiment
                .last_start_time
                .store(end_time.to_bits(), Ordering::Release);
            Ok(row_id)
        })
    }

    async fn prepare_write(
        &self,
        write: &Write,
        reservation: Option<&crate::logger::pending_auth::Reservation>,
    ) -> Result<ExperimentMetadata, crate::BraintrustError> {
        let prepare = async {
            write.0.wait(write.1).await;
            self.ensure_registered().await
        };
        match reservation {
            Some(reservation) => reservation.wait(prepare).await,
            None => prepare.await,
        }
    }

    /// Start a new root span for this experiment.
    ///
    /// The builder starts with this experiment as its parent. Explicitly replacing
    /// `parent_info` selects another destination under the same credentials.
    /// IDs are fresh by default; explicit IDs follow [`SpanBuilder::row_id`]'s
    /// new-span write semantics.
    ///
    /// Use this for more control over span lifecycle. Once called, `log()` on
    /// this experiment is rejected unless it allows concurrent spans.
    #[must_use = "await or call blocking_wait to obtain the result"]
    pub fn start_span(&self) -> crate::Completion<SpanBuilder<S>, crate::BraintrustError> {
        self.called_start_span.store(true, Ordering::Release);
        let experiment = self.clone();
        crate::operation::submit(async move { experiment.registered_span_builder().await })
    }

    /// Register the experiment and switch it to explicit spans.
    async fn registered_span_builder(&self) -> crate::Result<SpanBuilder<S>> {
        self.called_start_span.store(true, Ordering::Release);
        let metadata = self.ensure_registered().await?;
        {
            let mut builder = SpanBuilder::new(
                self.submitter.clone(),
                self.token.clone(),
                self.org_id.clone(),
            )
            .parent_info(ParentSpanInfo::Experiment {
                object_id: metadata.experiment_id.clone(),
            })
            .span_type(SpanType::Eval);
            if let Some(org) = &self.org_name {
                builder = builder.org_name(org.clone());
            }
            Ok(builder)
        }
    }

    /// Log feedback on an existing span/record.
    ///
    /// Use this to add scores, comments, or other feedback after the initial log.
    pub fn log_feedback(
        &self,
        id: &str,
        feedback: Feedback,
    ) -> crate::Completion<(), crate::BraintrustError> {
        let reservation = match self.submitter.reserve_pending() {
            Ok(reservation) => reservation,
            Err(error) => return crate::Completion::rejected(error),
        };
        let experiment = self.clone();
        let id = id.to_owned();
        let write = self.writes.start();
        crate::operation::submit(async move {
            let metadata = experiment
                .prepare_write(&write, reservation.as_ref())
                .await?;
            let _write = write;

            // Create a merge payload for the existing span
            let mut scores = HashMap::new();
            if let Some(fb_scores) = feedback.scores {
                scores = fb_scores;
            }

            let mut metadata_map = Map::new();
            if let Some(fb_metadata) = feedback.metadata {
                metadata_map = fb_metadata;
            }

            // Add feedback-specific fields to metadata
            if let Some(comment) = feedback.comment {
                metadata_map.insert("comment".to_string(), Value::String(comment));
            }
            if let Some(source) = feedback.source {
                metadata_map.insert("source".to_string(), Value::String(source));
            }

            // Note: We don't set project_name here because the destination is
            // determined by the experiment_id via parent_info.
            let payload = SpanPayload {
                row_id: id.to_string(),
                span_id: id.to_string(), // Use same ID for merge
                is_merge: true,
                span_components: None,
                org_id: experiment.org_id.clone(),
                org_name: experiment.org_name.clone(),
                project_name: None,
                input: None,
                output: None,
                expected: feedback.expected,
                error: None,
                scores: (!scores.is_empty()).then_some(scores),
                metadata: (!metadata_map.is_empty()).then_some(metadata_map),
                metrics: None,
                tags: feedback.tags,
                context: None,
                span_attributes: None,
                extra: HashMap::new(),
            };

            let parent_info = ParentSpanInfo::Experiment {
                object_id: metadata.experiment_id.clone(),
            };

            let credential = Credential::token_value(experiment.token.clone());
            if let Some(reservation) = reservation {
                reservation.publish(|capacity| {
                    Ok(vec![experiment.submitter.submit_reserved(
                        credential,
                        payload,
                        Some(parent_info),
                        None,
                        capacity.ok_or_else(|| {
                            crate::BraintrustError::Background("missing pending capacity".into())
                        })?,
                    )])
                })?;
            } else {
                drop(
                    experiment
                        .submitter
                        .submit(credential, payload, Some(parent_info), None),
                );
            }
            Ok(())
        })
    }

    /// Get a summary of the experiment's performance.
    ///
    /// This flushes pending data and fetches aggregated scores from the API.
    /// If a base experiment is configured, comparison data will be included.
    #[must_use = "await or call blocking_wait to obtain the result"]
    pub fn summarize(&self) -> crate::Completion<ExperimentSummary, crate::BraintrustError> {
        let experiment = self.clone();
        crate::operation::submit(async move {
            // Flush all pending data first
            experiment.flush().await?;

            let metadata = experiment.ensure_registered().await?;

            // Try to get base experiment for comparison
            let base_exp_id = experiment
                .fetch_base_experiment()
                .await
                .ok()
                .flatten()
                .map(|b| b.id);

            // Fetch comparison data from API
            let comparison = experiment
                .submitter
                .fetch_experiment_comparison(
                    &experiment.token,
                    &metadata.experiment_id,
                    base_exp_id.as_deref(),
                )
                .await?;

            // Build summary from comparison response
            let mut summary = ExperimentSummary::new(
                experiment.project_name.clone(),
                metadata.experiment_name.clone(),
                Some(metadata.project_id.clone()),
                Some(metadata.experiment_id.clone()),
            );

            // Set comparison experiment name if present
            if let Some(base_name) = comparison.base_experiment_name {
                summary.set_comparison_experiment_name(base_name);
            }

            // Convert scores from comparison response
            let scores: HashMap<String, ScoreSummary> = comparison
                .scores
                .into_iter()
                .map(|(name, data)| {
                    let mut score_summary = ScoreSummary::new(name.clone(), data.score);
                    if let Some(diff) = data.diff {
                        score_summary.set_diff(diff);
                    }
                    if let Some(improvements) = data.improvements {
                        score_summary.set_improvements(improvements);
                    }
                    if let Some(regressions) = data.regressions {
                        score_summary.set_regressions(regressions);
                    }
                    (name, score_summary)
                })
                .collect();
            summary.set_scores(scores);

            // Convert metrics from comparison response
            if !comparison.metrics.is_empty() {
                let metrics: HashMap<String, MetricSummary> = comparison
                    .metrics
                    .into_iter()
                    .map(|(name, data)| {
                        let mut metric_summary = MetricSummary::new(name.clone(), data.metric);
                        if let Some(diff) = data.diff {
                            metric_summary.set_diff(diff);
                        }
                        if let Some(improvements) = data.improvements {
                            metric_summary.set_improvements(improvements);
                        }
                        if let Some(regressions) = data.regressions {
                            metric_summary.set_regressions(regressions);
                        }
                        (name, metric_summary)
                    })
                    .collect();
                summary.set_metrics(metrics);
            }

            Ok(summary)
        })
    }

    /// Flush this experiment's writes started before this call to Braintrust.
    #[must_use = "await or call blocking_wait to observe delivery"]
    pub fn flush(&self) -> crate::Completion<(), crate::BraintrustError> {
        let experiment = self.clone();
        let cutoff = self.writes.cutoff();
        let flush = self
            .submitter
            .tracks_pending()
            .then(|| self.submitter.flush());
        crate::operation::submit(async move {
            experiment.writes.wait(cutoff).await;
            flush
                .unwrap_or_else(|| experiment.submitter.flush())
                .await
                .map(|_| ())
                .map_err(Into::into)
        })
    }

    /// Get the experiment ID (after registration).
    pub fn experiment_id(&self) -> Option<String> {
        self.lazy_metadata
            .get()
            .and_then(|m| m.as_ref().ok())
            .map(|m| m.experiment_id.clone())
    }

    /// Get the experiment name (after registration).
    pub fn experiment_name(&self) -> String {
        self.lazy_metadata
            .get()
            .and_then(|m| m.as_ref().ok())
            .map(|m| m.experiment_name.clone())
            .unwrap_or_else(|| {
                self.experiment_name
                    .clone()
                    .unwrap_or_else(|| "unnamed".to_string())
            })
    }

    /// Get the project containing this experiment.
    #[must_use = "await or call blocking_wait to obtain the result"]
    pub fn project(&self) -> crate::Completion<ProjectMetadata, crate::BraintrustError> {
        let experiment = self.clone();
        crate::operation::submit(async move {
            let metadata = experiment.ensure_registered().await?;
            Ok(ProjectMetadata {
                id: metadata.project_id.clone(),
                name: experiment.project_name.clone(),
            })
        })
    }

    /// Start a traced callback immediately, in a root span named `root`. Use
    /// [`Self::traced_with`] to name or otherwise configure the span.
    ///
    /// Awaiting observes the callback's result once its writes are delivered:
    /// after the callback, `traced` flushes as [`Self::flush`] does, so the
    /// root span and every other write through this experiment have been
    /// sent, including child spans started with [`Self::start_span`]. It fails
    /// if any of those writes failed while the callback ran, even one whose
    /// completion the callback dropped or that failed before the callback
    /// ended. A span built from a client or project handle belongs to that
    /// handle even when its parent is the root, so flush that handle to wait
    /// for it.
    ///
    /// The callback receives a root span that `traced` always ends:
    ///
    /// - The callback's return value is passed through unchanged. An application
    ///   error inside it is not inspected, so log it on the span if it should be
    ///   recorded as the span's error.
    /// - If the callback panics, the root span records the panic message as its
    ///   error and ends, the experiment's writes are flushed, and then the panic
    ///   resumes in whoever awaits the completion. A root span the callback
    ///   already ended is finished, so it does not record the panic message.
    /// - Dropping the completion does not cancel the callback or its writes.
    /// - If the SDK runtime stops before the callback finishes, the completion
    ///   reports [`ExecutionError::WorkerLost`](crate::ExecutionError::WorkerLost)
    ///   and the root span is left without an end time.
    ///
    /// ```no_run
    /// use braintrust_sdk_rust::{Experiment, SpanLog};
    /// use serde_json::json;
    /// # async fn example(experiment: &Experiment) -> anyhow::Result<()> {
    /// let result = experiment.traced(|span| async move {
    ///     span.log(SpanLog::builder().input(json!({"x": 1})).build());
    ///     1
    /// }).await?;
    /// assert_eq!(result, 1);
    /// # Ok(())
    /// # }
    /// ```
    pub fn traced<F, Fut, R>(&self, callback: F) -> crate::Completion<R, crate::BraintrustError>
    where
        F: FnOnce(SpanHandle<S>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = R> + Send,
        R: Send + 'static,
    {
        self.traced_with(|span| span, callback)
    }

    /// [`Self::traced`], with the root span configured by `configure` before
    /// it starts. The builder is the one [`Self::start_span`] returns, already
    /// named `root`.
    ///
    /// ```no_run
    /// use braintrust_sdk_rust::{Experiment, SpanType};
    /// # async fn example(experiment: &Experiment) -> anyhow::Result<()> {
    /// let result = experiment
    ///     .traced_with(
    ///         |span| span.name("checkout").span_type(SpanType::Task),
    ///         |_span| async move { 1 },
    ///     )
    ///     .await?;
    /// assert_eq!(result, 1);
    /// # Ok(())
    /// # }
    /// ```
    pub fn traced_with<C, F, Fut, R>(
        &self,
        configure: C,
        callback: F,
    ) -> crate::Completion<R, crate::BraintrustError>
    where
        C: FnOnce(SpanBuilder<S>) -> SpanBuilder<S> + Send + 'static,
        F: FnOnce(SpanHandle<S>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = R> + Send,
        R: Send + 'static,
    {
        // Reject top-level logs from the call, as `start_span` does, rather
        // than once the operation starts.
        self.called_start_span.store(true, Ordering::Release);
        let experiment = self.clone();
        crate::operation::submit(async move {
            let builder = experiment.registered_span_builder().await?.name("root");
            let span = configure(builder).build();
            let root = span.clone();
            // Keep failures of writes that finish before the flush below starts.
            let failures = experiment.submitter.watch_failures();
            let result = std::panic::AssertUnwindSafe(async move { callback(root).await })
                .catch_unwind()
                .await;
            if let Err(payload) = &result {
                span.log(
                    SpanLog::builder()
                        .error(serde_json::json!(panic_message(payload.as_ref())))
                        .build(),
                );
            }
            let end = span.end();
            // Capture all accepted experiment writes before awaiting delivery, and
            // drain them even if the root's final write fails.
            let flushed = experiment.flush().await;
            let result = match result {
                Ok(result) => result,
                // The span and its writes are finished; the operation re-raises
                // the panic for whoever awaits this completion.
                Err(payload) => std::panic::resume_unwind(payload),
            };
            end.await?;
            flushed?;
            if let Some(error) = failures.and_then(|failures| failures.error()) {
                return Err(error.into());
            }
            Ok(result)
        })
    }

    /// Update an existing span by ID, merging new data with existing data.
    ///
    /// This is useful for adding information to a span after it has been created,
    /// such as adding scores or metadata computed later.
    pub fn update_span(
        &self,
        id: &str,
        event: SpanLog,
    ) -> crate::Completion<(), crate::BraintrustError> {
        let reservation = match self.submitter.reserve_pending() {
            Ok(reservation) => reservation,
            Err(error) => return crate::Completion::rejected(error),
        };
        let experiment = self.clone();
        let id = id.to_owned();
        let write = self.writes.start();
        crate::operation::submit(async move {
            let metadata = experiment
                .prepare_write(&write, reservation.as_ref())
                .await?;
            let _write = write;

            let payload = SpanPayload {
                row_id: id.to_string(),
                span_id: id.to_string(),
                is_merge: true,
                span_components: None,
                org_id: experiment.org_id.clone(),
                org_name: experiment.org_name.clone(),
                project_name: None,
                input: event.input,
                output: event.output,
                expected: event.expected,
                error: event.error,
                scores: event.scores,
                metadata: event.metadata,
                metrics: event.metrics,
                tags: event.tags,
                context: event.context,
                span_attributes: event.name.map(|name| SpanAttributes {
                    name: Some(name),
                    span_type: None,
                    purpose: None,
                    extra: HashMap::new(),
                }),
                extra: HashMap::new(),
            };

            let parent_info = ParentSpanInfo::Experiment {
                object_id: metadata.experiment_id.clone(),
            };

            let credential = Credential::token_value(experiment.token.clone());
            if let Some(reservation) = reservation {
                reservation.publish(|capacity| {
                    Ok(vec![experiment.submitter.submit_reserved(
                        credential,
                        payload,
                        Some(parent_info),
                        None,
                        capacity.ok_or_else(|| {
                            crate::BraintrustError::Background("missing pending capacity".into())
                        })?,
                    )])
                })?;
            } else {
                drop(
                    experiment
                        .submitter
                        .submit(credential, payload, Some(parent_info), None),
                );
            }
            Ok(())
        })
    }

    /// Fetch the base experiment used for comparison.
    ///
    /// Returns `None` if no base experiment has been configured or detected.
    #[must_use = "await or call blocking_wait to obtain the result"]
    pub fn fetch_base_experiment(
        &self,
    ) -> crate::Completion<Option<BaseExperimentInfo>, crate::BraintrustError> {
        let experiment = self.clone();
        crate::operation::submit(async move {
            let metadata = experiment.ensure_registered().await?;
            experiment
                .submitter
                .fetch_base_experiment(&experiment.token, &metadata.experiment_id)
                .await
        })
    }

    /// Export experiment context for distributed tracing.
    ///
    /// Use this to pass experiment context to another process or service,
    /// allowing spans created there to be linked to this experiment.
    #[must_use = "await or call blocking_wait to obtain the result"]
    pub fn export(&self) -> crate::Completion<ExportedExperiment, crate::BraintrustError> {
        let experiment = self.clone();
        crate::operation::submit(async move {
            let metadata = experiment.ensure_registered().await?;
            Ok(ExportedExperiment {
                object_type: "experiment".to_string(),
                object_id: metadata.experiment_id.clone(),
            })
        })
    }

    /// Ensure the experiment is registered, returning cached metadata.
    pub(crate) async fn ensure_registered(&self) -> crate::Result<ExperimentMetadata> {
        // Cache failures too: retrying an ambiguous registration could create duplicates.
        self.lazy_metadata
            .get_or_init(|| async {
                let mut request =
                    ExperimentRegisterRequest::new(self.project_name.clone(), self.org_id.clone());
                request.experiment_name = self.experiment_name.clone();
                request.description = self.description.clone();
                request.base_experiment = self.base_experiment.clone();
                request.metadata = self.metadata.clone();
                request.tags = self.tags.clone();
                request.public = self.public;
                request.update = self.update;
                request.repo_info = self.repo_info.clone().map(|repo| {
                    let mut value = crate::api::ExperimentRepoInfo::default();
                    value.commit = repo.commit;
                    value.branch = repo.branch;
                    value.tag = repo.tag;
                    value.dirty = repo.dirty;
                    value.author_name = repo.author_name;
                    value.author_email = repo.author_email;
                    value.commit_message = repo.commit_message;
                    value.commit_time = repo.commit_time;
                    value
                });

                self.submitter
                    .register_experiment(&self.token, request)
                    .await
                    .map(|response| ExperimentMetadata {
                        project_id: response.project.id,
                        experiment_id: response.experiment.id,
                        experiment_name: response.experiment.name,
                    })
                    .map_err(Arc::new)
            })
            .await
            .clone()
            .map_err(crate::BraintrustError::Resource)
    }

    /// Create an internal span for log() calls.
    async fn create_internal_span(
        &self,
        metadata: &ExperimentMetadata,
        start_time: f64,
    ) -> SpanHandle<S> {
        let parent_info = ParentSpanInfo::Experiment {
            object_id: metadata.experiment_id.clone(),
        };

        // Note: When using ParentSpanInfo::Experiment, we don't need project_name
        // because the destination is determined by the experiment_id.
        let mut builder = SpanBuilder::new(
            Arc::clone(&self.submitter),
            self.token.clone(),
            self.org_id.clone(),
        )
        .parent_info(parent_info)
        .span_type(SpanType::Eval)
        .start_time(start_time);

        if let Some(org_name) = &self.org_name {
            builder = builder.org_name(org_name.clone());
        }

        builder.build()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BraintrustClient, TokenProvider};
    use std::time::Duration;
    use tokio::sync::{oneshot, Notify, Semaphore};
    use wiremock::{
        matchers::{header, method, path},
        Mock, MockServer, ResponseTemplate,
    };

    #[tokio::test]
    async fn traced_waits_for_child_delivery_and_reports_child_failure() {
        struct GatedToken {
            entered: Notify,
            release: Semaphore,
        }
        #[async_trait::async_trait]
        impl TokenProvider for GatedToken {
            async fn token(&self) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
                self.entered.notify_one();
                self.release.acquire().await?.forget();
                Ok("child-token".into())
            }
        }

        for (fail_root, fail_child) in [(false, false), (false, true), (true, false)] {
            let server = MockServer::builder().start().await;
            Mock::given(method("POST"))
                .and(path("/api/experiment/register"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "project": {"id": "project", "name": "project"},
                    "experiment": {"id": "experiment", "name": "experiment"}
                })))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/logs3"))
                .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
                .mount(&server)
                .await;
            if fail_root || fail_child {
                let token = if fail_root {
                    "root-token"
                } else {
                    "child-token"
                };
                Mock::given(method("POST"))
                    .and(path("/logs3"))
                    .and(header("authorization", format!("Bearer {token}")))
                    .respond_with(ResponseTemplate::new(400).set_body_string("write rejected"))
                    .with_priority(1)
                    .mount(&server)
                    .await;
            }
            let client = BraintrustClient::builder()
                .skip_login(true)
                .api_url(server.uri())
                .app_url(server.uri())
                .build()
                .await
                .unwrap();
            let experiment = client
                .experiment_builder_with_credentials("root-token", "org")
                .project_name("project")
                .build()
                .unwrap();
            let gate = Arc::new(GatedToken {
                entered: Notify::new(),
                release: Semaphore::new(0),
            });
            let child_gate = gate.clone();
            // A child in the experiment's scope, as `start_span` creates, but with
            // separate credentials so its preparation can stall without delaying
            // the root batch. No public builder sets other credentials in this
            // scope, so the test uses the experiment's submitter directly.
            let submitter = experiment.submitter.clone();
            let (root_sender, root_receiver) = oneshot::channel();
            let mut traced = experiment.traced(move |root| async move {
                let child = submitter
                    .span_builder_with_token_provider(child_gate, "org")
                    .parent_info(root.export().unwrap().to_parent_span_info().unwrap())
                    .name("child")
                    .build();
                drop(child.end());
                assert!(root_sender.send(root).is_ok());
                42
            });
            tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
                .await
                .unwrap();
            let root = root_receiver.await.unwrap();
            let root_result = tokio::time::timeout(Duration::from_secs(5), root.end())
                .await
                .unwrap();
            assert_eq!(root_result.is_err(), fail_root);
            let premature = tokio::time::timeout(Duration::from_millis(100), &mut traced).await;
            gate.release.add_permits(1);
            let returned_early = premature.is_ok();
            let result = match premature {
                Ok(result) => result,
                Err(_) => tokio::time::timeout(Duration::from_secs(5), traced)
                    .await
                    .unwrap(),
            };
            // Drain the gated write even when running against the broken implementation.
            let _ = experiment.flush().await;
            assert!(
                !returned_early,
                "traced returned before its child was delivered"
            );
            assert_eq!(result.is_err(), fail_root || fail_child);
            if !fail_root && !fail_child {
                assert_eq!(result.unwrap(), 42);
            }
        }
    }
}
