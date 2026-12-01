//! Experiment support for tracking logged events across model versions.
//!
//! Experiments allow you to:
//! - Log evaluation events with input, output, expected, and scores
//! - Compare results against baseline experiments
//! - Get aggregated summaries of experiment performance
//!
//! # Example
//!
//! ```no_run
//! use braintrust_sdk_rust::{BraintrustClient, SpanLog};
//! use serde_json::json;
//! # async fn example(client: &BraintrustClient) -> anyhow::Result<()> {
//! let experiment = client
//!     .experiment_builder().await?
//!     .project_name("my-project")
//!     .experiment_name("gpt-4-baseline")
//!     .build()?;
//!
//! let id = experiment.log(
//!     SpanLog::builder()
//!         .input(json!({"question": "What is 2+2?"}))
//!         .output(json!({"answer": "4"}))
//!         .expected(json!({"answer": "4"}))
//!         .score("accuracy", 1.0)
//!         .build()
//! ).await?;
//!
//! experiment.flush().await?;
//! # Ok(())
//! # }
//! ```

// Internal API module (not public)
pub(crate) mod api;

// Public modules
mod builder;
mod experiment;
mod feedback;
mod metadata;
mod summary;

// Public re-exports
pub use builder::{ExperimentBuilder, ExperimentBuilderError};
pub use experiment::Experiment;
pub use feedback::{feedback_builder, Feedback, FeedbackBuilder};
pub use metadata::{
    repo_info_builder, BaseExperimentInfo, ExportedExperiment, GitMetadataCollect,
    GitMetadataField, GitMetadataSettings, ProjectMetadata, RepoInfo, RepoInfoBuilder,
};
pub use summary::{ExperimentSummary, MetricSummary, ScoreSummary};
