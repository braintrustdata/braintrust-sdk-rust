use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::sync::{Arc, Mutex};

use super::{CaseError, DatasetVersionRef};
use crate::SpanHandle;

/// A single test case for evaluation: an input and an optional expected value.
///
/// `E` is the type of the expected (reference) value. A case does not depend
/// on the task's output type, so the same cases can be read for tasks with
/// different outputs. In an evaluation the expected type defaults to the
/// output type; see [`EvalDefinition::with_expected`](super::EvalDefinition::with_expected)
/// for an expected type that differs from it.
#[derive(Debug, Clone, Serialize, Deserialize, bon::Builder)]
pub struct Case<I, E> {
    /// The input to the task
    pub(crate) input: I,
    /// The expected value (optional)
    pub(crate) expected: Option<E>,
    /// Additional metadata for this case
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) metadata: Option<Map<String, Value>>,
    /// Tags for categorizing this case
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tags: Option<Vec<String>>,
    /// Unique identifier for this case
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<String>,
    /// Transaction ID for dataset linking
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) xact_id: Option<String>,
    /// Creation timestamp
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) created: Option<String>,
}

impl<I, E> Default for Case<I, E>
where
    I: Default,
{
    fn default() -> Self {
        Self {
            input: I::default(),
            expected: None,
            metadata: None,
            tags: None,
            id: None,
            xact_id: None,
            created: None,
        }
    }
}

/// One named score produced by a scorer for a case.
///
/// A score is either a number or explicitly skipped. Evaluation runs accept
/// numbers that are finite and between 0 and 1, and report any other value as
/// a failure of the scorer that produced it. Skipped scores mean the scorer
/// chose not to judge this case. They stay in the case result, serialize their
/// value as `null`, and are left out of summary statistics and recorded scores.
///
/// ```
/// use braintrust_sdk_rust::eval::Score;
/// let scored = Score::new("accuracy", 0.75);
/// assert_eq!(scored.score(), Some(0.75));
/// let skipped = Score::skipped("relevance");
/// assert!(skipped.is_skipped());
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Score {
    /// Name of the score metric
    pub(crate) name: String,
    /// Numeric score value, or `None` for a skipped score.
    pub(crate) score: Option<f64>,
    /// Additional metadata about the score
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) metadata: Option<Map<String, Value>>,
}

impl Score {
    /// A numeric score.
    pub fn new(name: impl Into<String>, score: f64) -> Self {
        Self {
            name: name.into(),
            score: Some(score),
            metadata: None,
        }
    }

    /// A score the scorer chose not to produce for this case.
    pub fn skipped(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            score: None,
            metadata: None,
        }
    }

    /// Attach metadata explaining this score.
    pub fn with_metadata(mut self, metadata: Map<String, Value>) -> Self {
        self.metadata = Some(metadata);
        self
    }

    pub fn name(&self) -> &str {
        &self.name
    }
    /// The numeric value, or `None` if the score was skipped.
    pub fn score(&self) -> Option<f64> {
        self.score
    }
    pub fn is_skipped(&self) -> bool {
        self.score.is_none()
    }
    pub fn metadata(&self) -> Option<&Map<String, Value>> {
        self.metadata.as_ref()
    }
}

/// Collection of scores
pub type Scores = Vec<Score>;

/// Arguments passed to a scorer.
///
/// `E` is the expected value's type, which defaults to the output type `O`.
#[derive(Debug, bon::Builder)]
pub struct ScorerArgs<'a, I, O, E = O> {
    /// The input that was provided
    pub(crate) input: &'a I,
    /// The output that was produced
    pub(crate) output: &'a O,
    /// The expected value (if available)
    pub(crate) expected: Option<&'a E>,
    /// Metadata from the case
    pub(crate) metadata: Option<&'a Map<String, Value>>,
    /// The scorer's own span when the run is recorded.
    pub(crate) span: Option<&'a SpanHandle>,
}

/// Result of evaluating a single case
#[derive(Debug, Serialize)]
pub struct EvalResult<I, O, E = O> {
    /// The input that was provided
    pub(crate) input: I,
    /// The output that was produced (None if task failed)
    pub(crate) output: Option<O>,
    /// The expected value (if available)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) expected: Option<E>,
    /// Scores from all scorers
    pub(crate) scores: Scores,
    /// Metadata from the case and task
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) metadata: Option<Map<String, Value>>,
    /// Tags from the case and task
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) tags: Option<Vec<String>>,
    /// Computation failures, with task/scorer identity and original causes.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) errors: Vec<CaseError>,
    /// Source case identity and dataset transaction information.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) case_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) xact_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) created: Option<String>,
    /// Span ID for this evaluation
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) span_id: Option<crate::SpanId>,
}

/// Aggregated score statistics
#[derive(Debug, Clone, Serialize)]
pub struct ScoreStats {
    /// Name of the score metric
    pub(crate) name: String,
    /// Average score across all cases
    pub(crate) mean: f64,
    /// Minimum score
    pub(crate) min: f64,
    /// Maximum score
    pub(crate) max: f64,
    /// Number of scores
    pub(crate) count: usize,
}

/// Experiment identity captured before a recorded run reads cases.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvalRecording {
    pub(crate) project_id: String,
    pub(crate) experiment_id: String,
    pub(crate) experiment_name: String,
}

/// Summary of evaluation results
#[derive(Debug, Serialize)]
pub struct EvalSummary<I, O, E = O> {
    /// Name of the evaluation
    pub(crate) name: String,
    /// All individual results
    pub(crate) results: Vec<EvalResult<I, O, E>>,
    /// Aggregated score statistics
    pub(crate) score_stats: Vec<ScoreStats>,
    /// Total number of cases evaluated
    pub(crate) total_cases: usize,
    /// Cases without task/scorer errors, independently of recording status.
    pub(crate) successful_cases: usize,
    /// Cases with task/scorer errors, independently of recording status.
    pub(crate) failed_cases: usize,
    /// Full dataset provenance captured before source consumption.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) dataset: Option<DatasetVersionRef>,
    /// Resolved recording target; absent for local runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) recording: Option<EvalRecording>,
}

impl<I, O, E> EvalSummary<I, O, E> {
    /// Compute statistics from scores that were actually produced, including
    /// successful scorers in cases where another scorer failed.
    ///
    /// Statistics are listed in the order their score names first appear in
    /// `results`. Skipped scores are not counted, so a name whose scores were
    /// all skipped has no statistics.
    pub(crate) fn compute_stats(results: &[EvalResult<I, O, E>]) -> Vec<ScoreStats> {
        let mut order: Vec<(String, Vec<f64>)> = Vec::new();
        let mut index = std::collections::HashMap::new();
        for score in results.iter().flat_map(|result| &result.scores) {
            // Record the name's position even when this score is skipped, so a
            // skipped first appearance still sets the order.
            let slot = *index.entry(score.name.clone()).or_insert_with(|| {
                order.push((score.name.clone(), Vec::new()));
                order.len() - 1
            });
            if let Some(value) = score.score {
                order[slot].1.push(value);
            }
        }
        order
            .into_iter()
            .filter(|(_, scores)| !scores.is_empty())
            .map(|(name, scores)| {
                let count = scores.len();
                let mean = scores.iter().sum::<f64>() / count as f64;
                let min = scores.iter().copied().fold(f64::INFINITY, f64::min);
                let max = scores.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                ScoreStats {
                    name,
                    mean,
                    min,
                    max,
                    count,
                }
            })
            .collect()
    }
}

/// Hooks provided to tasks for instrumentation and metadata.
///
/// `E` is the expected value's type, which defaults to the output type `O`.
pub struct TaskHooks<'a, I, O, E = O> {
    /// Optional span handle supplied by the recording adapter.
    pub(crate) span: Option<&'a SpanHandle>,
    /// Expected value (if available)
    pub(crate) expected: Option<&'a E>,
    /// Mutable metadata map for the task to add context
    pub(crate) metadata: Arc<Mutex<Map<String, Value>>>,
    /// Mutable tags list for the task to add categorization
    pub(crate) tags: Arc<Mutex<Vec<String>>>,
    /// Phantom data for the input and output types
    _phantom: std::marker::PhantomData<fn() -> (I, O)>,
}

impl<'a, I, O> TaskHooks<'a, I, O> {
    /// Hooks recording to `span`, with an expected value of the output type.
    /// Use [`with_expected`](Self::with_expected) for another expected type.
    pub fn new(span: &'a SpanHandle, expected: Option<&'a O>) -> Self {
        Self::for_case(Some(span), expected, None, None)
    }

    /// Hooks for computation without a client, runtime or recording span,
    /// with an expected value of the output type. Use
    /// [`local_with_expected`](Self::local_with_expected) for another
    /// expected type.
    pub fn local(expected: Option<&'a O>) -> Self {
        Self::for_case(None, expected, None, None)
    }
}

impl<'a, I, O, E> TaskHooks<'a, I, O, E> {
    /// [`new`](TaskHooks::new) with an expected value of its own type `E`.
    pub fn with_expected(span: &'a SpanHandle, expected: Option<&'a E>) -> Self {
        Self::for_case(Some(span), expected, None, None)
    }

    /// [`local`](TaskHooks::local) with an expected value of its own type `E`.
    pub fn local_with_expected(expected: Option<&'a E>) -> Self {
        Self::for_case(None, expected, None, None)
    }

    pub(crate) fn for_case(
        span: Option<&'a SpanHandle>,
        expected: Option<&'a E>,
        metadata: Option<Map<String, Value>>,
        tags: Option<Vec<String>>,
    ) -> Self {
        Self {
            span,
            expected,
            metadata: Arc::new(Mutex::new(metadata.unwrap_or_default())),
            tags: Arc::new(Mutex::new(tags.unwrap_or_default())),
            _phantom: std::marker::PhantomData,
        }
    }

    pub(crate) fn rebind<'b>(
        &self,
        span: Option<&'b SpanHandle>,
        expected: Option<&'b E>,
    ) -> TaskHooks<'b, I, O, E> {
        TaskHooks {
            span,
            expected,
            metadata: self.metadata.clone(),
            tags: self.tags.clone(),
            _phantom: std::marker::PhantomData,
        }
    }

    /// Add metadata key-value pair
    pub fn add_metadata(&self, key: impl Into<String>, value: Value) {
        if let Ok(mut metadata) = self.metadata.lock() {
            metadata.insert(key.into(), value);
        }
    }

    /// Add a tag
    pub fn add_tag(&self, tag: impl Into<String>) {
        if let Ok(mut tags) = self.tags.lock() {
            let tag = tag.into();
            if !tags.contains(&tag) {
                tags.push(tag);
            }
        }
    }

    /// Get all metadata
    pub fn get_metadata(&self) -> Option<Map<String, Value>> {
        self.metadata.lock().ok().map(|m| m.clone())
    }

    /// Get all tags
    pub fn get_tags(&self) -> Option<Vec<String>> {
        self.tags.lock().ok().map(|t| t.clone())
    }
}

impl<I, E> Case<I, E> {
    pub fn input(&self) -> &I {
        &self.input
    }
    pub fn expected(&self) -> Option<&E> {
        self.expected.as_ref()
    }
    pub fn metadata(&self) -> Option<&Map<String, Value>> {
        self.metadata.as_ref()
    }
    pub fn tags(&self) -> Option<&Vec<String>> {
        self.tags.as_ref()
    }
    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }
    pub fn xact_id(&self) -> Option<&str> {
        self.xact_id.as_deref()
    }
    pub fn created(&self) -> Option<&str> {
        self.created.as_deref()
    }
}
impl<'a, I, O, E> ScorerArgs<'a, I, O, E> {
    pub fn input(&self) -> &'a I {
        self.input
    }
    pub fn output(&self) -> &'a O {
        self.output
    }
    pub fn expected(&self) -> Option<&'a E> {
        self.expected
    }
    pub fn metadata(&self) -> Option<&'a Map<String, Value>> {
        self.metadata
    }
    /// This scorer's span in a recorded run, for attaching nested traces such
    /// as an LLM judge's calls. `None` for local runs and direct calls.
    pub fn span(&self) -> Option<&'a SpanHandle> {
        self.span
    }
}
impl<I, O, E> EvalResult<I, O, E> {
    pub fn input(&self) -> &I {
        &self.input
    }
    /// Take ownership of the computed output, if the task succeeded.
    pub fn into_output(self) -> Option<O> {
        self.output
    }
    pub fn output(&self) -> Option<&O> {
        self.output.as_ref()
    }
    pub fn expected(&self) -> Option<&E> {
        self.expected.as_ref()
    }
    pub fn scores(&self) -> &[Score] {
        &self.scores
    }
    pub fn metadata(&self) -> Option<&Map<String, Value>> {
        self.metadata.as_ref()
    }
    pub fn tags(&self) -> Option<&Vec<String>> {
        self.tags.as_ref()
    }
    pub fn errors(&self) -> &[CaseError] {
        &self.errors
    }
    pub fn case_id(&self) -> Option<&str> {
        self.case_id.as_deref()
    }
    pub fn xact_id(&self) -> Option<&str> {
        self.xact_id.as_deref()
    }
    pub fn created(&self) -> Option<&str> {
        self.created.as_deref()
    }
    /// The case's root span ID, when the case was traced.
    pub fn span_id(&self) -> Option<&crate::SpanId> {
        self.span_id.as_ref()
    }
}
impl ScoreStats {
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn mean(&self) -> f64 {
        self.mean
    }
    pub fn min(&self) -> f64 {
        self.min
    }
    pub fn max(&self) -> f64 {
        self.max
    }
    pub fn count(&self) -> usize {
        self.count
    }
}
impl EvalRecording {
    pub fn project_id(&self) -> &str {
        &self.project_id
    }
    pub fn experiment_id(&self) -> &str {
        &self.experiment_id
    }
    pub fn experiment_name(&self) -> &str {
        &self.experiment_name
    }
}
impl<I, O, E> EvalSummary<I, O, E> {
    pub fn name(&self) -> &str {
        &self.name
    }
    /// Take ownership of the case results without cloning them.
    pub fn into_results(self) -> Vec<EvalResult<I, O, E>> {
        self.results
    }
    pub fn results(&self) -> &[EvalResult<I, O, E>] {
        &self.results
    }
    pub fn score_stats(&self) -> &[ScoreStats] {
        &self.score_stats
    }
    pub fn total_cases(&self) -> usize {
        self.total_cases
    }
    pub fn successful_cases(&self) -> usize {
        self.successful_cases
    }
    pub fn failed_cases(&self) -> usize {
        self.failed_cases
    }
    pub fn dataset(&self) -> Option<&DatasetVersionRef> {
        self.dataset.as_ref()
    }
    pub fn recording(&self) -> Option<&EvalRecording> {
        self.recording.as_ref()
    }
    /// Summarize the run as an experiment, as the TypeScript SDK reports it
    /// and the `bt` CLI reads it. Case inputs and outputs are left out.
    ///
    /// Each score is the mean of the scores the run produced; no comparison
    /// with another experiment is made, so diffs, improvements and
    /// regressions are absent. A run without recording is named after the
    /// evaluation and has no IDs.
    pub fn experiment_summary(&self, project_name: impl Into<String>) -> crate::ExperimentSummary {
        let mut summary = match &self.recording {
            Some(recording) => crate::ExperimentSummary::new(
                project_name.into(),
                recording.experiment_name.clone(),
                Some(recording.project_id.clone()),
                Some(recording.experiment_id.clone()),
            ),
            None => {
                crate::ExperimentSummary::new(project_name.into(), self.name.clone(), None, None)
            }
        };
        summary.set_scores(
            self.score_stats
                .iter()
                .map(|stats| {
                    let score = crate::ScoreSummary::new(stats.name.clone(), stats.mean);
                    (stats.name.clone(), score)
                })
                .collect(),
        );
        summary
    }
}
impl<'a, I, O, E> TaskHooks<'a, I, O, E> {
    pub fn span(&self) -> Option<&'a SpanHandle> {
        self.span
    }
    pub fn expected(&self) -> Option<&'a E> {
        self.expected
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(scores: Scores) -> EvalResult<(), ()> {
        EvalResult {
            input: (),
            output: None,
            expected: None,
            scores,
            metadata: None,
            tags: None,
            errors: Vec::new(),
            case_id: None,
            xact_id: None,
            created: None,
            span_id: None,
        }
    }

    #[test]
    fn stats_follow_first_appearance_even_when_it_was_skipped() {
        let results = [
            result(vec![Score::skipped("a"), Score::new("b", 0.5)]),
            result(vec![Score::new("a", 1.0), Score::new("b", 0.5)]),
            result(vec![Score::skipped("never")]),
        ];
        let stats = EvalSummary::compute_stats(&results);
        let names: Vec<_> = stats.iter().map(|stats| stats.name.as_str()).collect();
        assert_eq!(names, ["a", "b"]);
        assert_eq!(stats[0].count, 1);
        assert_eq!(stats[0].mean, 1.0);
    }
}
