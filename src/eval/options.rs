use serde_json::{Map, Value};

use super::{source::CaseSource, EvalConfigError, EvalDefinition};

/// Options for running an evaluation
#[derive(bon::Builder)]
pub struct EvalOpts<I, O, E = O> {
    /// Name of the evaluation
    pub(crate) name: String,
    /// Owned source providing test cases
    pub(crate) source: CaseSource<I, E>,
    /// Reusable task and ordered scorers
    pub(crate) definition: EvalDefinition<I, O, E>,
    /// Braintrust project for recording; falls back to the client default project.
    pub(crate) project_name: Option<String>,
    /// Experiment name for recording; defaults to the evaluation name.
    pub(crate) experiment_name: Option<String>,
    /// Experiment metadata, recorded when the experiment is registered.
    /// Case metadata is not affected.
    pub(crate) metadata: Option<Map<String, Value>>,
    /// Experiment tags, recorded when the experiment is registered. Tags must
    /// be unique. Case tags are not affected.
    pub(crate) tags: Option<Vec<String>>,
    /// Maximum number of cases evaluated at once. Zero is rejected.
    ///
    /// Unset by default, which means no limit, as in the TypeScript SDK: each
    /// case starts as soon as the source yields it, so a large source is read
    /// ahead and held in memory while its cases run. Set a limit for large
    /// sources or for tasks with rate limits. Outbound requests stay bounded
    /// by the process-wide request limit in `ServiceConfig` either way.
    pub(crate) max_concurrency: Option<usize>,
    /// Suppress default terminal output (default: false). An explicit reporter takes precedence.
    #[builder(default = false)]
    pub(crate) quiet: bool,
    /// Explicit reporter; overrides the default terminal output.
    pub(crate) reporter: Option<Box<dyn super::EvalReporter<I, O, E>>>,
}

impl<I, O, E> EvalOpts<I, O, E> {
    /// Set run-owned output, overriding the default reporter.
    pub fn with_reporter(mut self, reporter: impl super::EvalReporter<I, O, E> + 'static) -> Self {
        self.reporter = Some(Box::new(reporter));
        self
    }

    pub(crate) fn take_reporter(&mut self) -> Box<dyn super::EvalReporter<I, O, E>> {
        self.reporter.take().unwrap_or_else(|| {
            if self.quiet {
                Box::new(super::SilentReporter)
            } else {
                Box::new(super::TerminalReporter::default())
            }
        })
    }
    /// Validate execution options without reading cases or creating recording work.
    ///
    /// Rejects a zero concurrency limit and a definition with no scorers.
    pub fn validate(&self) -> std::result::Result<(), EvalConfigError> {
        if self.max_concurrency == Some(0) {
            return Err(EvalConfigError::ZeroConcurrency);
        }
        if self.definition.scorers().is_empty() {
            return Err(EvalConfigError::NoScorers {});
        }
        Ok(())
    }
}
