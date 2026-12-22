use serde_json::{Map, Value};

use super::{source::CaseSource, submission::RunReporter, EvalConfigError, EvalDefinition};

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
    /// Defaults to no limit, matching the TypeScript SDK. Cases can accumulate
    /// in memory as the source yields them. Use `.max_concurrency(5)` to keep
    /// the previous Rust SDK default, or set a limit for large sources and
    /// rate-limited callbacks. The `ServiceConfig` request limit applies to SDK
    /// requests. Requests made directly by callbacks have their own limits.
    pub(crate) max_concurrency: Option<usize>,
    /// Suppress default terminal output (default: false). An explicit reporter takes precedence.
    #[builder(default = false)]
    pub(crate) quiet: bool,
    /// Explicit reporter; overrides the default terminal output.
    pub(crate) reporter: Option<Box<dyn super::EvalReporter<I, O, E>>>,
    /// Ordered reporters that replace the default terminal reporter.
    pub(crate) reporters: Option<Vec<RunReporter<I, O, E>>>,
}

impl<I, O, E> EvalOpts<I, O, E> {
    /// Set run-owned output, overriding the default reporter.
    pub fn with_reporter(mut self, reporter: impl super::EvalReporter<I, O, E> + 'static) -> Self {
        self.reporters = None;
        self.reporter = Some(Box::new(reporter));
        self
    }

    /// Replace the default terminal reporter with an ordered list of reporters.
    ///
    /// An empty list suppresses terminal reporting. A reporter that fails is
    /// disabled without affecting the evaluation or other reporters.
    pub fn with_reporters(mut self, reporters: Vec<Box<dyn super::EvalReporter<I, O, E>>>) -> Self {
        self.reporter = None;
        self.reporters = Some(reporters);
        self
    }

    pub(crate) fn take_reporter(&mut self) -> Box<dyn super::EvalReporter<I, O, E>> {
        self.reporter.take().unwrap_or_else(|| {
            if self.quiet || self.reporters.is_some() {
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
