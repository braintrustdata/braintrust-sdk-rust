//! Evaluation framework for Braintrust
//!
//! The eval module provides a type-safe framework for running evaluations on AI systems.
//! It allows you to:
//! - Define test datasets with input/expected output pairs
//! - Run tasks (LLM calls, model inference, etc.) on each input
//! - Score outputs using built-in or custom scorers
//! - Aggregate results and track experiments

mod blocking;
// The local run executor in the next change is the first caller.
#[allow(dead_code)]
mod case_runner;
mod definition;
mod error;
mod into_scores;
mod scorer;
mod task;
mod types;

pub use definition::EvalDefinition;
pub use error::{CaseError, EvalConfigError, InvalidScore};

// Re-export public API
pub use into_scores::IntoScores;
pub use scorer::{scorer, ExactMatch, LevenshteinScorer, NumericDiffScorer, Scorer, SyncFnScorer};
pub use task::{task, SimpleFnTask, SyncFnTask, Task};
pub use types::{
    Case, CaseBuilder, EvalResult, EvalSummary, Score, ScoreStats, ScorerArgs, ScorerArgsBuilder,
    Scores, TaskHooks,
};
