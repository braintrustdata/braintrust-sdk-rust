use serde::{ser::SerializeStruct, Serialize, Serializer};

/// A computation failure retains its stage and original application error.
/// Other scorers still run after a scorer failure; task failures skip scoring.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CaseError {
    #[error("task failed: {source}")]
    Task {
        #[source]
        source: anyhow::Error,
    },
    #[error("scorer {name} failed: {source}")]
    Scorer {
        name: String,
        #[source]
        source: anyhow::Error,
    },
}
impl Serialize for CaseError {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut state = serializer.serialize_struct(
            "CaseError",
            match self {
                Self::Task { .. } => 2,
                Self::Scorer { .. } => 3,
            },
        )?;
        let (stage, source) = match self {
            Self::Task { source } => ("task", source),
            Self::Scorer { name, source } => {
                state.serialize_field("name", name)?;
                ("scorer", source)
            }
        };
        state.serialize_field("stage", stage)?;
        state.serialize_field("message", &source.to_string())?;
        state.end()
    }
}

/// A score an evaluation run rejected. The run reports it as a
/// [`CaseError::Scorer`] failure of the scorer that produced it, keeps that
/// case's other valid scores, and leaves the rejected score out of results,
/// statistics, reporting and recording.
///
/// Within one case each score name may appear once. Scores are checked in
/// scorer definition order, so when two scorers produce the same name the
/// earlier scorer's value is kept and the later one is rejected.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum InvalidScore {
    #[error("score name must not be blank")]
    BlankName,
    /// Numeric scores must be finite and between 0 and 1.
    #[error("score {name} is {value}, which is not between 0 and 1")]
    #[non_exhaustive]
    OutOfRange { name: String, value: f64 },
    #[error("score {name} was already produced for this case")]
    #[non_exhaustive]
    Duplicate { name: String },
}

/// Invalid evaluation definitions are rejected before source access or recording.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum EvalConfigError {
    #[error("evaluation concurrency must be greater than zero")]
    ZeroConcurrency,
    #[error("scorer at index {index} must have a nonblank name")]
    EmptyScorerName { index: usize },
    #[error("duplicate scorer name: {name}")]
    DuplicateScorerName { name: String },
    /// The definition has nothing to score cases with. Runs reject this when
    /// they start; definitions may still be built without scorers.
    // Classifiers (SDK-678) will also satisfy this requirement once supported.
    #[error("evaluation must have at least one scorer")]
    #[non_exhaustive]
    NoScorers {},
}

/// Run-level failures retain their boundary and source location.
/// Case indices are zero-based; None denotes run-level recording work.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum EvalRunFailure {
    #[error(transparent)]
    Config(#[from] EvalConfigError),
    #[error("case source failed at index {case_index}: {source}")]
    Source {
        case_index: usize,
        #[source]
        source: super::SourceError,
    },
    #[error("recording failed for case {case_index:?}: {source}")]
    Recording {
        case_index: Option<usize>,
        #[source]
        source: crate::BraintrustError,
    },
    #[error("reporting failed at {stage:?} for case {case_index:?}: {source}")]
    Reporting {
        stage: super::ReportStage,
        case_index: Option<usize>,
        #[source]
        source: super::ReportError,
    },
    #[error(transparent)]
    Execution(#[from] crate::ExecutionError),
    #[error(transparent)]
    Admission(#[from] crate::EnqueueError),
}

/// An incomplete run preserves finished case results and every run-level failure.
/// Case computation errors remain in those results rather than aborting the run.
/// Recording and reporting failures preserve computed results and their success counts.
pub struct EvalRunError<I, O, E = O> {
    pub(crate) failures: Vec<EvalRunFailure>,
    pub(crate) partial: Option<Box<super::EvalSummary<I, O, E>>>,
}
impl<I, O, E> EvalRunError<I, O, E> {
    pub(crate) fn new(failure: EvalRunFailure) -> Self {
        Self {
            failures: vec![failure],
            partial: None,
        }
    }
}
impl<I, O, E> std::fmt::Debug for EvalRunError<I, O, E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvalRunError")
            .field("failures", &self.failures)
            .field(
                "completed_cases",
                &self.partial.as_ref().map(|summary| summary.results.len()),
            )
            .finish()
    }
}
impl<I, O, E> std::fmt::Display for EvalRunError<I, O, E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(first) = self.failures.first() {
            write!(f, "{first}")?;
        }
        if self.failures.len() > 1 {
            write!(f, " ({} run failures)", self.failures.len())?;
        }
        Ok(())
    }
}
impl<I, O, E> std::error::Error for EvalRunError<I, O, E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.failures
            .first()
            .map(|failure| failure as &dyn std::error::Error)
    }
}
impl<I, O, E> From<EvalConfigError> for EvalRunError<I, O, E> {
    fn from(error: EvalConfigError) -> Self {
        Self::new(EvalRunFailure::Config(error))
    }
}
impl<I, O, E> From<crate::BraintrustError> for EvalRunError<I, O, E> {
    fn from(source: crate::BraintrustError) -> Self {
        Self::new(EvalRunFailure::Recording {
            case_index: None,
            source,
        })
    }
}
impl<I, O, E> From<crate::ExecutionError> for EvalRunError<I, O, E> {
    fn from(error: crate::ExecutionError) -> Self {
        Self::new(EvalRunFailure::Execution(error))
    }
}
impl<I, O, E> From<crate::EnqueueError> for EvalRunError<I, O, E> {
    fn from(error: crate::EnqueueError) -> Self {
        Self::new(EvalRunFailure::Admission(error))
    }
}

impl<I, O, E> EvalRunError<I, O, E> {
    pub fn failures(&self) -> &[EvalRunFailure] {
        &self.failures
    }
    /// Recover completed cases without cloning inputs or outputs.
    pub fn into_partial(self) -> Option<super::EvalSummary<I, O, E>> {
        self.partial.map(|summary| *summary)
    }
    pub fn partial(&self) -> Option<&super::EvalSummary<I, O, E>> {
        self.partial.as_deref()
    }
}
