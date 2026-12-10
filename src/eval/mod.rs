//! Evaluation framework for Braintrust
//!
//! The eval module provides a type-safe framework for running evaluations on AI systems.
//! It allows you to:
//! - Define test datasets with inputs and expected values
//! - Run tasks (LLM calls, model inference, etc.) on each input
//! - Score outputs using built-in or custom scorers
//! - Aggregate results and track experiments
//!
//! # Example
//!
//! ```no_run
//! use braintrust_sdk_rust::*;
//! use braintrust_sdk_rust::eval::*;
//!
//! # async fn example() -> anyhow::Result<()> {
//! let client = BraintrustClient::builder()
//!     .api_key("sk-...")
//!     .build()
//!     .await?;
//!
//! let cases = vec![
//!     Case::builder().input("hello".to_string()).expected("HELLO".to_string()).build(),
//! ];
//!
//! // Reuse this definition with a fresh source and options for every run.
//! let definition = EvalDefinition::new(
//!     Box::new(task(|input: &String, _hooks| Box::pin(async move {
//!         Ok(input.to_uppercase())
//!     }))),
//!     vec![Box::new(ExactMatch::new())],
//! )?;
//! let completion = client.eval(EvalOpts::builder()
//!             .name("uppercase-eval".to_string())
//!             .source(cases.into())
//!             .definition(definition.clone())
//!             .build());
//! let result = completion.await?;
//!
//! println!("Results: {:?}", result);
//! # Ok(())
//! # }
//! ```
//!
//! # Compatibility
//!
//! The evaluation API is designed so routine additions do not break existing
//! tasks, scorers or reporters:
//!
//! - Tasks receive [`TaskHooks`] and scorers receive [`ScorerArgs`]. Both have
//!   private fields and accessor methods, so new per-case context, such as a
//!   trial index, parameters, trace access or a cancellation signal, arrives as
//!   new accessors without changing callback signatures.
//! - Optional trait methods have defaults ([`Task::run_blocking`],
//!   [`Scorer::score_blocking`] and every [`EvalReporter`] method), so new
//!   optional hooks are added the same way.
//! - Cases, options, results and summaries are built through constructors or
//!   builders and read through accessors. Public enums, and error variants with
//!   fields, are `#[non_exhaustive]`, so match them with a wildcard arm or `..`.
//! - Expected values have their own type parameter, `E`, which defaults to the
//!   output type `O` on tasks, scorers, hooks, results, options and reporters.
//!   Cases and sources are typed by input and expected value only. Code written
//!   for `E = O` keeps compiling when another evaluation uses a different
//!   expected type through [`EvalDefinition::with_expected`].
//! - A [`Score`] can be [skipped](Score::skipped) to say a scorer could not judge
//!   a case. Classifiers or other non-numeric results would be a separate trait
//!   beside [`Scorer`] rather than a change to its return type.
//! - Recording targets and case provenance are run options and sources
//!   ([`EvalOpts`], [`CaseSource`], [`DatasetCaseSource`]), so new targets and
//!   sources are additional options.
//!
//! Runs have no public cancellation. Dropping a run's completion does not cancel
//! it: admitted cases finish and their recordings are finalized.

mod blocking;
mod bt_runner;
mod case_runner;
mod cli_session;
mod definition;
mod error;
mod executor;
mod into_scores;
mod options;
mod recorder;
mod reporter;
mod run;
mod scorer;
mod source;
mod submission;
mod task;
mod types;

pub use crate::score::InvalidScore;
pub use cli_session::{BtEvalError, BtFinishError, BtInitError};
pub use definition::EvalDefinition;
pub use error::{CaseError, EvalConfigError, EvalRunError, EvalRunFailure};

// Re-export public API
pub use bt_runner::{summary_to_value, BtEvalRunner};
pub use into_scores::IntoScores;
pub use options::{EvalOpts, EvalOptsBuilder};
pub use reporter::{
    EvalReporter, JsonlReporter, ReportError, ReportStage, SilentReporter, TerminalReporter,
};
pub use run::run;
pub use scorer::{scorer, ExactMatch, LevenshteinScorer, NumericDiffScorer, Scorer, SyncFnScorer};
pub use source::{
    CaseSource, DatasetCaseSource, DatasetVersionRef, DatasetVersionRefBuilder, SourceError,
};
pub use task::{task, SimpleFnTask, SyncFnTask, Task};
pub use types::{
    Case, CaseBuilder, EvalRecording, EvalResult, EvalSummary, Score, ScoreStats, ScorerArgs,
    ScorerArgsBuilder, Scores, TaskHooks,
};
