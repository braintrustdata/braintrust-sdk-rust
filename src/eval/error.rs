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
}
