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
    Http(#[from] HttpError),
    #[error("network error: {0}")]
    Network(String),
    #[error("API error ({status}): {message}")]
    #[non_exhaustive]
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

/// A failed HTTP exchange, such as a connection, TLS, timeout or response
/// body failure.
///
/// The underlying failure, when there is one, is available through
/// [`std::error::Error::source`].
#[derive(Debug)]
pub struct HttpError {
    inner: reqwest::Error,
}

impl HttpError {
    pub(crate) fn new(inner: reqwest::Error) -> Self {
        Self { inner }
    }

    /// The response status code, if the failure carries one.
    pub fn status(&self) -> Option<u16> {
        self.inner.status().map(|status| status.as_u16())
    }

    /// The URL of the request, if known.
    pub fn url(&self) -> Option<&str> {
        self.inner.url().map(|url| url.as_str())
    }

    /// Whether the request timed out.
    pub fn is_timeout(&self) -> bool {
        self.inner.is_timeout()
    }

    /// Whether the connection could not be established.
    pub fn is_connect(&self) -> bool {
        self.inner.is_connect()
    }

    /// Whether the request could not be built, so retrying it cannot succeed.
    pub(crate) fn is_builder(&self) -> bool {
        self.inner.is_builder()
    }
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.inner.fmt(f)
    }
}

impl std::error::Error for HttpError {
    // Display already includes the transport error's own message, so chain
    // from its source rather than repeating it.
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        std::error::Error::source(&self.inner)
    }
}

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
