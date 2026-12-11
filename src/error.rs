use thiserror::Error;

#[derive(Debug, Error)]
#[non_exhaustive]
pub enum BraintrustError {
    /// A failure shared by every operation that depends on the same work,
    /// such as a client's background login or an experiment's registration.
    #[error(transparent)]
    Resource(std::sync::Arc<BraintrustError>),
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("network error: {0}")]
    Network(String),
    #[error("API error ({status}): {message}")]
    Api { status: u16, message: String },
    #[error("internal channel closed")]
    ChannelClosed,
    #[error("background task failed: {0}")]
    Background(String),
    /// Top-level `Experiment::log` was called after
    /// spans were started on the experiment, and was rejected before queuing.
    #[error(
        "cannot log at the top level of an experiment that has started spans; \
         log on a span from traced() or start_span(), or allow concurrent spans \
         with ExperimentLogOptions"
    )]
    LogMixedWithSpans,
    /// The call carried an invalid score and was rejected before queuing.
    #[error(transparent)]
    InvalidScore(#[from] crate::InvalidScore),
}

pub type Result<T> = std::result::Result<T, BraintrustError>;

// Compatibility for resource APIs that still return BraintrustError while the
// public operation surfaces migrate to typed completion errors.
impl From<crate::FlushError> for BraintrustError {
    fn from(error: crate::FlushError) -> Self {
        if let crate::FlushError::Delivery(failure) = &error {
            if let Some(Self::Api { status, message }) =
                failure.cause.cause().downcast_ref::<Self>()
            {
                return Self::Api {
                    status: *status,
                    message: message.clone(),
                };
            }
        }
        Self::Background(error.to_string())
    }
}
impl From<crate::ExecutionError> for BraintrustError {
    fn from(error: crate::ExecutionError) -> Self {
        Self::Background(error.to_string())
    }
}

impl From<crate::WriteError> for BraintrustError {
    fn from(error: crate::WriteError) -> Self {
        if let crate::WriteError::InvalidScore(invalid) = error {
            return Self::InvalidScore(invalid);
        }
        if let crate::WriteError::Delivery(cause) = &error {
            if let Some(Self::Api { status, message }) = cause.cause().downcast_ref::<Self>() {
                return Self::Api {
                    status: *status,
                    message: message.clone(),
                };
            }
        }
        Self::Background(error.to_string())
    }
}
