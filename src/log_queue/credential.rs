use crate::api::ingest_key::{IngestKey, InvalidIngestKey};
use std::borrow::Cow;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::pin::Pin;
use std::sync::Arc;

/// The error a [`TokenProvider`] returns when it cannot supply a token.
pub type TokenError = Box<dyn std::error::Error + Send + Sync>;

/// The future returned by [`TokenProvider::token`].
pub type TokenFuture<'a> = Pin<Box<dyn Future<Output = Result<String, TokenError>> + Send + 'a>>;

/// Supplies the bearer token for queued uploads when they are sent.
///
/// Tokens must be API keys. Ingest keys are rejected, because spans need to know
/// when they are created that they use one; pass them to
/// [`BraintrustClientBuilder::ingest_key`](crate::BraintrustClientBuilder::ingest_key).
///
/// The queue calls [`TokenProvider::token`] on the SDK service's runtime. Cache
/// tokens that are expensive to mint. Set the timeout with
/// `token_provider_timeout` on the [service configuration](crate::ServiceConfig)
/// builder. Failed calls are retried like uploads. Once retries run out, the rows
/// waiting on it are dropped and counted in [`crate::DroppedRows::upload_failed`].
///
/// Implement it with `#[async_trait]`, or by returning a boxed future from a
/// method with the same signature that `#[async_trait]` generates:
///
/// ```
/// use braintrust_sdk_rust::{TokenFuture, TokenProvider};
///
/// struct Static(String);
///
/// impl TokenProvider for Static {
///     fn token<'a, 'f>(&'a self) -> TokenFuture<'f>
///     where
///         'a: 'f,
///         Self: 'f,
///     {
///         Box::pin(async move { Ok(self.0.clone()) })
///     }
/// }
/// ```
pub trait TokenProvider: Send + Sync {
    /// Return the token for the next upload.
    // The lifetimes match `#[async_trait]`'s expansion, so implementations
    // written with the macro keep compiling.
    fn token<'a, 'f>(&'a self) -> TokenFuture<'f>
    where
        'a: 'f,
        Self: 'f;
}

/// How a queued item authenticates its upload.
#[derive(Clone)]
pub(crate) enum Credential {
    Token(Arc<str>),
    /// Fetched when the item is sent. Items share a credential only if they share
    /// the provider `Arc`.
    Provider(Arc<dyn TokenProvider>),
    /// Selects the endpoint and project too, and can only write logs.
    Ingest(Arc<IngestKey>),
    /// An unusable ingest key. It is never sent; writes fail with the reason.
    Invalid(InvalidIngestKey),
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Token(_) => "Token([redacted])",
            Self::Provider(_) => "TokenProvider",
            Self::Ingest(_) => "IngestKey([redacted])",
            Self::Invalid(_) => "Invalid([redacted])",
        })
    }
}

impl Credential {
    /// The credential for an API key or ingest key.
    pub(crate) fn token_value(token: String) -> Self {
        match IngestKey::parse(&token) {
            Ok(None) => Self::Token(Arc::from(token)),
            Ok(Some(key)) => Self::Ingest(Arc::new(key)),
            Err(error) => Self::Invalid(error),
        }
    }

    pub(crate) fn ingest_key(&self) -> Option<&Arc<IngestKey>> {
        match self {
            Self::Ingest(key) => Some(key),
            _ => None,
        }
    }

    /// Identifies the credential when no organization is known. Providers are
    /// identified by instance, matching how they partition work.
    pub(crate) fn stand_in(&self) -> String {
        match self {
            Self::Token(token) => token.to_string(),
            Self::Provider(provider) => format!("provider:{:p}", Arc::as_ptr(provider)),
            Self::Ingest(key) => key.token().to_owned(),
            Self::Invalid(error) => error.to_string(),
        }
    }

    pub(crate) async fn token(&self) -> std::result::Result<Cow<'_, str>, anyhow::Error> {
        match self {
            Self::Token(token) => Ok(Cow::Borrowed(token.as_ref())),
            Self::Provider(provider) => tokio::time::timeout(
                crate::service::config().token_provider_timeout,
                provider.token(),
            )
            .await
            .map_err(|_| anyhow::anyhow!("token provider timed out"))?
            .map_err(|error| anyhow::anyhow!("token provider failed: {error}"))
            .and_then(|token| match IngestKey::parse(&token) {
                Ok(None) => Ok(Cow::Owned(token)),
                _ => anyhow::bail!("token providers must return API keys, not ingest keys"),
            }),
            Self::Ingest(key) => Ok(Cow::Borrowed(key.token())),
            Self::Invalid(error) => Err((*error).into()),
        }
    }
}

impl PartialEq for Credential {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Token(a), Self::Token(b)) => a == b,
            (Self::Provider(a), Self::Provider(b)) => {
                std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b))
            }
            (Self::Ingest(a), Self::Ingest(b)) => a == b,
            (Self::Invalid(a), Self::Invalid(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for Credential {}

impl Hash for Credential {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Self::Token(token) => token.hash(state),
            Self::Provider(provider) => Arc::as_ptr(provider).cast::<()>().hash(state),
            Self::Ingest(key) => key.hash(state),
            Self::Invalid(error) => error.hash(state),
        }
    }
}
