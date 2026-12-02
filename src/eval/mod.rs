//! Evaluation framework for Braintrust
//!
//! The eval module provides a type-safe framework for running evaluations on AI systems.
//! It allows you to:
//! - Define test datasets with input/expected output pairs
//! - Run tasks (LLM calls, model inference, etc.) on each input
//! - Score outputs using built-in or custom scorers
//! - Aggregate results and track experiments

mod blocking;
mod case_runner;
mod definition;
mod error;
mod executor;
mod options;
mod reporter;
mod run;
mod scorer;
mod source;
mod submission;
mod task;
mod types;

pub use definition::EvalDefinition;
pub use error::{CaseError, EvalConfigError, EvalRunError, EvalRunFailure, InvalidScore};

// Re-export public API
pub use options::{EvalOpts, EvalOptsBuilder};
pub use reporter::{
    EvalReporter, JsonlReporter, ReportError, ReportStage, SilentReporter, TerminalReporter,
};
pub use run::run;
pub use scorer::{scorer, ExactMatch, LevenshteinScorer, NumericDiffScorer, Scorer, SyncFnScorer};
pub use source::{CaseSource, SourceError};
pub use task::{task, SimpleFnTask, SyncFnTask, Task};
pub use types::{
    Case, CaseBuilder, EvalResult, EvalSummary, Score, ScoreStats, ScorerArgs, ScorerArgsBuilder,
    Scores, TaskHooks,
};
