//! Builder for creating experiments.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::Arc;

use serde_json::{Map, Value};
use tokio::sync::OnceCell;

use crate::experiments::experiment::Experiment;
use crate::experiments::metadata::RepoInfo;
use crate::span::SpanSubmitter;

/// Error type for ExperimentBuilder validation.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum ExperimentBuilderError {
    /// Project name is required but was not provided.
    MissingProjectName,
    /// An experiment tag was given more than once.
    #[non_exhaustive]
    DuplicateTag {
        /// The repeated tag.
        tag: String,
    },
}

impl fmt::Display for ExperimentBuilderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingProjectName => {
                write!(f, "project_name is required but was not provided")
            }
            Self::DuplicateTag { tag } => write!(f, "duplicate experiment tag: {tag}"),
        }
    }
}

impl std::error::Error for ExperimentBuilderError {}

/// Builder for creating experiments with lazy registration.
///
/// Create one through `BraintrustClient::experiment_builder()`.
#[allow(private_bounds)]
pub struct ExperimentBuilder<S: SpanSubmitter> {
    submitter: Arc<S>,
    token: String,
    org_id: String,
    org_name: Option<String>,
    project_name: Option<String>,
    experiment_name: Option<String>,
    description: Option<String>,
    dataset_id: Option<String>,
    dataset_version: Option<String>,
    base_experiment: Option<String>,
    metadata: Option<Map<String, Value>>,
    tags: Option<Vec<String>>,
    public: Option<bool>,
    update: Option<bool>,
    repo_info: Option<RepoInfo>,
}

impl<S: SpanSubmitter> Clone for ExperimentBuilder<S> {
    fn clone(&self) -> Self {
        Self {
            submitter: Arc::clone(&self.submitter),
            token: self.token.clone(),
            org_id: self.org_id.clone(),
            org_name: self.org_name.clone(),
            project_name: self.project_name.clone(),
            experiment_name: self.experiment_name.clone(),
            description: self.description.clone(),
            dataset_id: self.dataset_id.clone(),
            dataset_version: self.dataset_version.clone(),
            base_experiment: self.base_experiment.clone(),
            metadata: self.metadata.clone(),
            tags: self.tags.clone(),
            public: self.public,
            update: self.update,
            repo_info: self.repo_info.clone(),
        }
    }
}

#[allow(private_bounds)]
impl<S: SpanSubmitter + 'static> ExperimentBuilder<S> {
    /// Create a new ExperimentBuilder (internal use).
    pub(crate) fn new(
        submitter: Arc<S>,
        token: impl Into<String>,
        org_id: impl Into<String>,
    ) -> Self {
        Self {
            submitter,
            token: token.into(),
            org_id: org_id.into(),
            org_name: None,
            project_name: None,
            experiment_name: None,
            description: None,
            dataset_id: None,
            dataset_version: None,
            base_experiment: None,
            metadata: None,
            tags: None,
            public: None,
            update: None,
            repo_info: None,
        }
    }

    /// Set the organization name.
    pub fn org_name(mut self, org_name: impl Into<String>) -> Self {
        self.org_name = Some(org_name.into());
        self
    }

    /// Set the project name (required).
    pub fn project_name(mut self, project_name: impl Into<String>) -> Self {
        self.project_name = Some(project_name.into());
        self
    }

    /// Set the experiment name. If not provided, a name will be auto-generated.
    pub fn experiment_name(mut self, experiment_name: impl Into<String>) -> Self {
        self.experiment_name = Some(experiment_name.into());
        self
    }

    /// Associate this experiment with a dataset.
    pub fn dataset_id(mut self, id: impl Into<String>) -> Self {
        self.dataset_id = Some(id.into());
        self
    }
    /// Pin the associated dataset to a snapshot version.
    pub fn dataset_version(mut self, version: impl Into<String>) -> Self {
        self.dataset_version = Some(version.into());
        self
    }

    /// Set the experiment description.
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Set the base experiment name for comparison.
    pub fn base_experiment(mut self, base_experiment: impl Into<String>) -> Self {
        self.base_experiment = Some(base_experiment.into());
        self
    }

    /// Set the experiment metadata.
    pub fn metadata(mut self, metadata: Map<String, Value>) -> Self {
        self.metadata = Some(metadata);
        self
    }

    /// Add a single metadata entry.
    pub fn metadata_entry(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.metadata
            .get_or_insert_with(Map::new)
            .insert(key.into(), value.into());
        self
    }

    /// Set the experiment's tags, replacing any set before.
    ///
    /// Tags must be unique; [`build`](Self::build) rejects a repeated tag.
    pub fn tags(mut self, tags: Vec<String>) -> Self {
        self.tags = Some(tags);
        self
    }

    /// Add a single experiment tag.
    pub fn tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.get_or_insert_with(Vec::new).push(tag.into());
        self
    }

    /// Set whether the experiment is public.
    pub fn public(mut self, public: bool) -> Self {
        self.public = Some(public);
        self
    }

    /// Continue logging to an existing experiment instead of creating a new one.
    ///
    /// When set to `true`, if an experiment with the same name already exists,
    /// logging will continue to that experiment. If `false` (the default),
    /// a new experiment will always be created.
    pub fn update(mut self, update: bool) -> Self {
        self.update = Some(update);
        self
    }

    /// Set explicit repository information.
    ///
    /// This overrides any automatic git metadata collection.
    pub fn repo_info(mut self, repo_info: RepoInfo) -> Self {
        self.repo_info = Some(repo_info);
        self
    }

    /// Build the experiment. Returns an error if required fields are missing
    /// or a tag is repeated.
    pub fn build(self) -> std::result::Result<Experiment<S>, ExperimentBuilderError> {
        let project_name = self
            .project_name
            .ok_or(ExperimentBuilderError::MissingProjectName)?;
        if let Some(tags) = &self.tags {
            let mut seen = std::collections::HashSet::with_capacity(tags.len());
            if let Some(tag) = tags.iter().find(|tag| !seen.insert(tag.as_str())) {
                return Err(ExperimentBuilderError::DuplicateTag { tag: tag.clone() });
            }
        }

        Ok(Experiment {
            submitter: self.submitter.for_resource(&self.org_id),
            token: self.token,
            org_id: self.org_id,
            org_name: self.org_name,
            project_name,
            experiment_name: self.experiment_name,
            description: self.description,
            dataset_id: self.dataset_id,
            dataset_version: self.dataset_version,
            base_experiment: self.base_experiment,
            metadata: self.metadata,
            tags: self.tags,
            public: self.public,
            update: self.update,
            repo_info: self.repo_info,
            lazy_metadata: Arc::new(OnceCell::new()),
            last_start_time: Arc::new(AtomicU64::new(0)),
            called_start_span: Arc::new(AtomicBool::new(false)),
            writes: Default::default(),
        })
    }
}
