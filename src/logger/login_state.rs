use crate::api::ingest_key::LOGGING_ONLY;
use crate::error::{BraintrustError, Result};
use std::sync::Arc;

/// A read-only view of a client's login: its API key, organization and endpoints.
///
/// Obtain it from [`BraintrustClient::login_state`](crate::BraintrustClient::login_state)
/// or [`BraintrustClient::wait_for_login`](crate::BraintrustClient::wait_for_login).
/// The client records its login once; clones observe the same state, so a
/// view taken before login finishes reports the login once it does.
///
/// A client using an ingest key is logged in as soon as it is built. Its key is
/// the [`api_key`](Self::api_key), and it has no organization or endpoints.
#[derive(Clone)]
pub struct LoginState {
    inner: Arc<std::sync::OnceLock<LoginStateInner>>,
}

struct LoginStateInner {
    api_key: String,
    /// `None` when `api_key` is an ingest key.
    org: Option<LoginOrg>,
}

struct LoginOrg {
    org_id: String,
    org_name: String,
    api_url: String,
    app_url: String,
}

impl LoginState {
    /// Create a new empty login state.
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(std::sync::OnceLock::new()),
        }
    }

    /// Set the login state (can only be called once).
    /// Returns true if set successfully, false if already set.
    pub(crate) fn set(
        &self,
        api_key: String,
        org_id: String,
        org_name: String,
        api_url: String,
        app_url: String,
    ) -> bool {
        self.inner
            .set(LoginStateInner {
                api_key,
                org: Some(LoginOrg {
                    org_id,
                    org_name,
                    api_url,
                    app_url,
                }),
            })
            .is_ok()
    }

    /// Record an ingest key, which needs no login.
    pub(crate) fn set_ingest_key(&self, ingest_key: String) {
        let _ = self.inner.set(LoginStateInner {
            api_key: ingest_key,
            org: None,
        });
    }

    pub(crate) fn uses_ingest_key(&self) -> bool {
        self.inner.get().is_some_and(|inner| inner.org.is_none())
    }

    /// The API key, organization ID and name, for operations an ingest key
    /// cannot perform.
    pub(crate) fn organization(&self) -> Result<(String, String, String)> {
        let inner = self
            .inner
            .get()
            .ok_or_else(|| BraintrustError::InvalidConfig("Not logged in".into()))?;
        let org = inner
            .org
            .as_ref()
            .ok_or_else(|| BraintrustError::InvalidConfig(LOGGING_ONLY.into()))?;
        Ok((
            inner.api_key.clone(),
            org.org_id.clone(),
            org.org_name.clone(),
        ))
    }

    fn org(&self) -> Option<&LoginOrg> {
        self.inner.get()?.org.as_ref()
    }

    /// Check if logged in.
    pub fn is_logged_in(&self) -> bool {
        self.inner.get().is_some()
    }

    /// Get the API key or ingest key if logged in.
    pub fn api_key(&self) -> Option<String> {
        self.inner.get().map(|s| s.api_key.clone())
    }

    /// Get the org ID if logged in.
    pub fn org_id(&self) -> Option<String> {
        self.org().map(|org| org.org_id.clone())
    }

    /// Get the org name if logged in.
    pub fn org_name(&self) -> Option<String> {
        self.org().map(|org| org.org_name.clone())
    }

    /// Get the API URL if logged in.
    pub fn api_url(&self) -> Option<String> {
        self.org().map(|org| org.api_url.clone())
    }

    /// Get the app URL if logged in.
    pub fn app_url(&self) -> Option<String> {
        self.org().map(|org| org.app_url.clone())
    }
}

impl std::fmt::Debug for LoginState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct("LoginState");
        debug.field("is_logged_in", &self.is_logged_in());
        if self.is_logged_in() {
            debug.field("api_key", &"<redacted>");
        }
        if let Some(org) = self.org() {
            debug
                .field("org_id", &org.org_id)
                .field("org_name", &org.org_name)
                .field("api_url", &org.api_url)
                .field("app_url", &org.app_url);
        }
        debug.finish()
    }
}
