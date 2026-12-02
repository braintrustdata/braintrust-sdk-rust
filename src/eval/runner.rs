use serde_json::{Map, Value};

use super::{source::CaseSource, EvalConfigError, EvalDefinition};

/// Options for running an evaluation
#[derive(bon::Builder)]
pub struct EvalOpts<I, O> {
    /// Name of the evaluation
    pub(crate) name: String,
    /// Owned source providing test cases
    pub(crate) source: CaseSource<I, O>,
    /// Reusable task and ordered scorers
    pub(crate) definition: EvalDefinition<I, O>,
    /// Optional metadata for the evaluation
    pub(crate) metadata: Option<Map<String, Value>>,
    /// Optional tags for the evaluation
    pub(crate) tags: Option<Vec<String>>,
    /// Maximum concurrent evaluations (default: 5)
    #[builder(default = 5)]
    pub(crate) max_concurrency: usize,
    /// Suppress progress output (default: false)
    #[builder(default = false)]
    pub(crate) quiet: bool,
}

impl<I, O> EvalOpts<I, O> {
    /// Validate execution options without reading cases or creating recording work.
    pub fn validate(&self) -> std::result::Result<(), EvalConfigError> {
        if self.max_concurrency == 0 {
            return Err(EvalConfigError::ZeroConcurrency);
        }
        Ok(())
    }
}
