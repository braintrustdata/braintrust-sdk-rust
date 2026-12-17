use std::sync::Arc;

/// A read-only view of a client's login: its API key, organization and endpoints.
///
/// Obtain it from [`BraintrustClient::login_state`](crate::BraintrustClient::login_state)
/// or [`BraintrustClient::wait_for_login`](crate::BraintrustClient::wait_for_login).
/// The client records its login once; clones observe the same state, so a
/// view taken before login finishes reports the login once it does.
#[derive(Clone)]
pub struct LoginState {
    inner: Arc<std::sync::OnceLock<LoginStateInner>>,
}

struct LoginStateInner {
    api_key: String,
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
                org_id,
                org_name,
                api_url,
                app_url,
            })
            .is_ok()
    }

    /// Check if logged in.
    pub fn is_logged_in(&self) -> bool {
        self.inner.get().is_some()
    }

    /// Get the API key if logged in.
    pub fn api_key(&self) -> Option<String> {
        self.inner.get().map(|s| s.api_key.clone())
    }

    /// Get the org ID if logged in.
    pub fn org_id(&self) -> Option<String> {
        self.inner.get().map(|s| s.org_id.clone())
    }

    /// Get the org name if logged in.
    pub fn org_name(&self) -> Option<String> {
        self.inner.get().map(|s| s.org_name.clone())
    }

    /// Get the API URL if logged in.
    pub fn api_url(&self) -> Option<String> {
        self.inner.get().map(|s| s.api_url.clone())
    }

    /// Get the app URL if logged in.
    pub fn app_url(&self) -> Option<String> {
        self.inner.get().map(|s| s.app_url.clone())
    }
}

impl std::fmt::Debug for LoginState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct("LoginState");
        debug.field("is_logged_in", &self.is_logged_in());
        if let Some(inner) = self.inner.get() {
            debug
                .field("api_key", &"<redacted>")
                .field("org_id", &inner.org_id)
                .field("org_name", &inner.org_name)
                .field("api_url", &inner.api_url)
                .field("app_url", &inner.app_url);
        }
        debug.finish()
    }
}
