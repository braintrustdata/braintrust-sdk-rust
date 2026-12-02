//! Evaluation framework for Braintrust
//!
//! The eval module provides a type-safe framework for running evaluations on AI systems.
//! It allows you to:
//! - Define test datasets with input/expected output pairs
//! - Run tasks (LLM calls, model inference, etc.) on each input
//! - Score outputs using built-in or custom scorers
//! - Aggregate results and track experiments

mod error;
mod scorer;
mod task;
mod types;

pub use error::CaseError;

// Re-export public API
pub use scorer::{scorer, ExactMatch, LevenshteinScorer, NumericDiffScorer, Scorer, SyncFnScorer};
pub use task::{task, SimpleFnTask, SyncFnTask, Task};
pub use types::{
    Case, CaseBuilder, EvalResult, EvalSummary, Score, ScoreStats, ScorerArgs, ScorerArgsBuilder,
    Scores, TaskHooks,
};
